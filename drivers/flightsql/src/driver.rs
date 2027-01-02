use crate::metadata;
use crate::results::{FlightSqlQueryResult, arrow_to_rsql_data_type};
use arrow_array::{
    ArrayRef, BinaryArray, BooleanArray, Float32Array, Float64Array, Int8Array, Int16Array,
    Int32Array, Int64Array, RecordBatch, StringArray, UInt8Array, UInt16Array, UInt32Array,
    UInt64Array,
};
use arrow_flight::flight_service_client::FlightServiceClient;
use arrow_flight::sql::client::FlightSqlServiceClient;
use arrow_flight::{FlightInfo, Ticket};
use file_type::FileType;
use rsql_driver::{
    ColumnInfo, Error, Metadata, QueryResultExt, Result, ResultSchema, TypedConnection,
    TypedDriver, ValueRef,
};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use tonic::transport::Channel;
use url::Url;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "flightsql"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        Connection::new(url).await
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

#[derive(Debug)]
pub struct Connection {
    url: String,
    client: FlightSqlServiceClient<Channel>,
}

impl Connection {
    /// Creates a new connection to the `FlightSQL` database.
    ///
    /// # Errors
    /// if the connection to the database fails.
    pub async fn new(url: &str) -> Result<Self> {
        let parsed_url = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        let parameters: HashMap<String, String> = parsed_url.query_pairs().into_owned().collect();
        let scheme = parameters.get("scheme").map_or("https", String::as_str);
        let host = parsed_url
            .host_str()
            .ok_or_else(|| Error::invalid_url("Missing host"))?;
        let port = parsed_url.port().unwrap_or(31337);
        let connection_url = format!("{scheme}://{host}:{port}");
        let channel = Channel::from_shared(connection_url)
            .map_err(Error::io_from)?
            .connect()
            .await
            .map_err(Error::io_from)?;
        let service_client = FlightServiceClient::new(channel);
        let mut client = FlightSqlServiceClient::new_from_inner(service_client);
        let username = parsed_url.username();
        let password = parsed_url.password().map_or_default(ToString::to_string);

        if !username.is_empty() {
            let _ = client
                .handshake(username, &password)
                .await
                .map_err(Error::io_from)?;
        }

        Ok(Self {
            url: url.to_string(),
            client,
        })
    }

    /// Returns the connection client.
    pub(crate) const fn client_mut(&mut self) -> &mut FlightSqlServiceClient<Channel> {
        &mut self.client
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = FlightSqlQueryResult;

    fn url(&self) -> &str {
        &self.url
    }

    async fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        'c: 'p,
    {
        let mut query_result = self.query_refs(sql, params).await?;
        let mut rows = 0u64;
        while let Some(batch) = query_result.next_batch().await? {
            rows += u64::try_from(batch.num_rows()).unwrap_or(0);
        }
        Ok(rows)
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let mut statement = self
            .client
            .prepare(sql.to_string(), None)
            .await
            .map_err(Error::io_from)?;
        if !params.is_empty() {
            let batch = value_refs_to_record_batch(params)?;
            statement.set_parameters(batch).map_err(Error::io_from)?;
        }
        let flight_info = statement.execute().await.map_err(Error::io_from)?;
        convert_flight_info_to_query_result(&mut self.client, flight_info).await
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = metadata::get_metadata(self).await?;
        Ok(Arc::new(metadata))
    }
}

fn value_refs_to_record_batch(values: &[ValueRef<'_>]) -> Result<RecordBatch> {
    let columns: Vec<(String, ArrayRef)> = values
        .iter()
        .enumerate()
        .map(|(i, value)| {
            let name = format!("param{}", i + 1);
            let array: ArrayRef = match value {
                ValueRef::Null => Arc::new(StringArray::from(vec![None::<&str>])),
                ValueRef::Bool(v) => Arc::new(BooleanArray::from(vec![*v])),
                ValueRef::I8(v) => Arc::new(Int8Array::from(vec![*v])),
                ValueRef::I16(v) => Arc::new(Int16Array::from(vec![*v])),
                ValueRef::I32(v) => Arc::new(Int32Array::from(vec![*v])),
                ValueRef::I64(v) => Arc::new(Int64Array::from(vec![*v])),
                ValueRef::U8(v) => Arc::new(UInt8Array::from(vec![*v])),
                ValueRef::U16(v) => Arc::new(UInt16Array::from(vec![*v])),
                ValueRef::U32(v) => Arc::new(UInt32Array::from(vec![*v])),
                ValueRef::U64(v) => Arc::new(UInt64Array::from(vec![*v])),
                ValueRef::F32(v) => Arc::new(Float32Array::from(vec![*v])),
                ValueRef::F64(v) => Arc::new(Float64Array::from(vec![*v])),
                ValueRef::Str(v) | ValueRef::Json(v) => Arc::new(StringArray::from(vec![*v])),
                ValueRef::Bytes(v) => Arc::new(BinaryArray::from_vec(vec![*v])),
                _ => {
                    let s = value.to_string();
                    Arc::new(StringArray::from(vec![s.as_str()]))
                }
            };
            (name, array)
        })
        .collect();
    RecordBatch::try_from_iter(columns).map_err(Error::io_from)
}

/// Converts a `FlightInfo` object to a streaming [`FlightSqlQueryResult`] that lazily streams
/// `RecordBatch`es across all endpoints without buffering.
pub(crate) async fn convert_flight_info_to_query_result(
    client: &mut FlightSqlServiceClient<Channel>,
    mut flight_info: FlightInfo,
) -> Result<FlightSqlQueryResult> {
    let endpoints = std::mem::take(&mut flight_info.endpoint);
    let arrow_schema = flight_info.try_decode_schema().map_err(Error::io_from)?;

    let columns: Vec<ColumnInfo> = arrow_schema
        .fields
        .iter()
        .map(|field| {
            ColumnInfo::with_type(
                field.name(),
                arrow_to_rsql_data_type(field.data_type()),
                format!("{:?}", field.data_type()),
                Some(field.is_nullable()),
            )
        })
        .collect();
    let schema = ResultSchema::new(columns);

    let mut tickets: VecDeque<Ticket> = endpoints
        .into_iter()
        .filter_map(|endpoint| endpoint.ticket)
        .collect();

    let first_stream = if let Some(ticket) = tickets.pop_front() {
        Some(client.do_get(ticket).await.map_err(Error::io_from)?)
    } else {
        None
    };

    Ok(FlightSqlQueryResult::new(
        schema,
        client.clone(),
        first_stream,
        tickets,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_flight::encode::FlightDataEncoderBuilder;
    use arrow_flight::flight_service_server::{FlightService, FlightServiceServer};
    use arrow_flight::sql::server::{FlightSqlService, PeekableFlightDataStream};
    use arrow_flight::sql::{
        ActionCreatePreparedStatementRequest, ActionCreatePreparedStatementResult,
        CommandGetCatalogs, CommandGetDbSchemas, CommandPreparedStatementQuery,
        DoPutPreparedStatementResult,
    };
    use arrow_flight::{
        Action, FlightDescriptor, FlightEndpoint, HandshakeRequest, HandshakeResponse,
    };
    use futures_util::{Stream, TryStreamExt};
    use jiff::civil::Date;
    use rsql_driver::{Driver as DynDriver, QueryResult, RowExt, TypedConnectionExt};
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::{Context, Poll};
    use tokio::net::{TcpListener, TcpStream};
    use tonic::transport::Server;
    use tonic::{Request, Response, Status, Streaming};

    #[derive(Debug)]
    struct TcpListenerStream(TcpListener);

    impl Stream for TcpListenerStream {
        type Item = std::io::Result<TcpStream>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.0
                .poll_accept(cx)
                .map(|result| Some(result.map(|(stream, _)| stream)))
        }
    }

    #[derive(Debug, Default)]
    struct MockFlightSql {
        multi_calls: Arc<AtomicUsize>,
        second_err_calls: Arc<AtomicUsize>,
        fail_catalogs: Arc<AtomicBool>,
        fail_schemas: Arc<AtomicBool>,
    }

    fn make_int_batch(vals: Vec<i32>) -> RecordBatch {
        RecordBatch::try_from_iter(vec![("id", Arc::new(Int32Array::from(vals)) as ArrayRef)])
            .expect("batch")
    }

    fn internal_status(error: impl std::fmt::Display) -> Status {
        Status::internal(error.to_string())
    }

    fn batches_to_stream(
        batches: Vec<RecordBatch>,
    ) -> <MockFlightSql as FlightService>::DoGetStream {
        let schema = batches
            .first()
            .map_or_else(|| make_int_batch(vec![]).schema(), RecordBatch::schema);
        let input = futures_util::stream::iter(batches.into_iter().map(Ok));
        let encoded = FlightDataEncoderBuilder::new()
            .with_schema(schema)
            .build(input)
            .map_err(internal_status);
        Box::pin(encoded)
    }

    #[tonic::async_trait]
    impl FlightSqlService for MockFlightSql {
        type FlightService = Self;

        async fn do_handshake(
            &self,
            request: Request<Streaming<HandshakeRequest>>,
        ) -> std::result::Result<
            Response<
                Pin<Box<dyn Stream<Item = std::result::Result<HandshakeResponse, Status>> + Send>>,
            >,
            Status,
        > {
            let auth = request
                .metadata()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default();
            // Base64("bad:pass") == "YmFkOnBhc3M="
            if auth.contains("YmFkOnBhc3M=") {
                return Err(Status::unauthenticated("invalid credentials"));
            }
            let stream = futures_util::stream::iter(vec![Ok(HandshakeResponse {
                protocol_version: 0,
                payload: Vec::new().into(),
            })]);
            let mut resp = Response::new(Box::pin(stream)
                as Pin<
                    Box<dyn Stream<Item = std::result::Result<HandshakeResponse, Status>> + Send>,
                >);
            resp.metadata_mut().insert(
                "authorization",
                "Bearer mock-token".parse().expect("valid header"),
            );
            Ok(resp)
        }

        async fn do_action_create_prepared_statement(
            &self,
            query: ActionCreatePreparedStatementRequest,
            _request: Request<Action>,
        ) -> std::result::Result<ActionCreatePreparedStatementResult, Status> {
            if query.query == "FAIL_PREPARE" {
                return Err(Status::internal("prepare failed"));
            }
            Ok(ActionCreatePreparedStatementResult {
                prepared_statement_handle: query.query.into_bytes().into(),
                dataset_schema: Vec::new().into(),
                parameter_schema: Vec::new().into(),
            })
        }

        async fn do_put_prepared_statement_query(
            &self,
            query: CommandPreparedStatementQuery,
            request: Request<PeekableFlightDataStream>,
        ) -> std::result::Result<DoPutPreparedStatementResult, Status> {
            let _ = request
                .into_inner()
                .into_inner()
                .try_collect::<Vec<_>>()
                .await?;
            Ok(DoPutPreparedStatementResult {
                prepared_statement_handle: Some(query.prepared_statement_handle),
            })
        }

        async fn get_flight_info_prepared_statement(
            &self,
            query: CommandPreparedStatementQuery,
            request: Request<FlightDescriptor>,
        ) -> std::result::Result<Response<FlightInfo>, Status> {
            let sql = String::from_utf8_lossy(&query.prepared_statement_handle).into_owned();
            if sql == "FAIL_EXEC" {
                return Err(internal_status("execute failed"));
            }
            if sql == "BAD_SCHEMA" {
                let mut info = FlightInfo::new();
                info.schema = b"not-valid-ipc".as_slice().into();
                return Ok(Response::new(info));
            }
            let batch = make_int_batch(vec![1]);
            let ticket_bytes = request.into_inner().cmd;
            let info = FlightInfo::new()
                .try_with_schema(batch.schema().as_ref())
                .map_err(internal_status)?;

            let info = match sql.as_str() {
                "NO_ENDPOINTS" => info,
                "MULTI_ENDPOINT" | "SECOND_ENDPOINT_ERROR" => info
                    .with_endpoint(
                        FlightEndpoint::new().with_ticket(Ticket::new(ticket_bytes.clone())),
                    )
                    .with_endpoint(FlightEndpoint::new().with_ticket(Ticket::new(ticket_bytes))),
                _ => {
                    info.with_endpoint(FlightEndpoint::new().with_ticket(Ticket::new(ticket_bytes)))
                }
            };
            Ok(Response::new(info))
        }

        async fn do_get_prepared_statement(
            &self,
            query: CommandPreparedStatementQuery,
            _request: Request<Ticket>,
        ) -> std::result::Result<Response<<Self as FlightService>::DoGetStream>, Status> {
            let sql = String::from_utf8_lossy(&query.prepared_statement_handle).into_owned();
            match sql.as_str() {
                "MULTI_ENDPOINT" => {
                    let call = self.multi_calls.fetch_add(1, Ordering::SeqCst);
                    let batches = if call == 0 {
                        vec![make_int_batch(vec![]), make_int_batch(vec![10, 20])]
                    } else {
                        vec![make_int_batch(vec![30])]
                    };
                    Ok(Response::new(batches_to_stream(batches)))
                }
                "SECOND_ENDPOINT_ERROR" => {
                    let call = self.second_err_calls.fetch_add(1, Ordering::SeqCst);
                    if call == 0 {
                        Ok(Response::new(batches_to_stream(vec![make_int_batch(
                            vec![1],
                        )])))
                    } else {
                        Err(Status::internal("second endpoint failed"))
                    }
                }
                "STREAM_ERROR" => {
                    let stream = futures_util::stream::iter(vec![Err(Status::internal("boom"))]);
                    Ok(Response::new(Box::pin(stream)))
                }
                _ => Ok(Response::new(batches_to_stream(vec![make_int_batch(
                    vec![1, 2],
                )]))),
            }
        }

        async fn get_flight_info_catalogs(
            &self,
            _query: CommandGetCatalogs,
            request: Request<FlightDescriptor>,
        ) -> std::result::Result<Response<FlightInfo>, Status> {
            if self.fail_catalogs.load(Ordering::SeqCst) {
                return Err(Status::internal("catalogs error"));
            }
            let batch = RecordBatch::try_from_iter(vec![(
                "catalog_name",
                Arc::new(StringArray::from(vec!["Zebra", "alpha"])) as ArrayRef,
            )])
            .expect("catalogs batch");
            let info = FlightInfo::new()
                .try_with_schema(batch.schema().as_ref())
                .map_err(internal_status)?
                .with_endpoint(
                    FlightEndpoint::new().with_ticket(Ticket::new(request.into_inner().cmd)),
                );
            Ok(Response::new(info))
        }

        async fn do_get_catalogs(
            &self,
            _query: CommandGetCatalogs,
            _request: Request<Ticket>,
        ) -> std::result::Result<Response<<Self as FlightService>::DoGetStream>, Status> {
            let batch = RecordBatch::try_from_iter(vec![(
                "catalog_name",
                Arc::new(StringArray::from(vec!["Zebra", "alpha"])) as ArrayRef,
            )])
            .expect("catalogs batch");
            Ok(Response::new(batches_to_stream(vec![batch])))
        }

        async fn get_flight_info_schemas(
            &self,
            _query: CommandGetDbSchemas,
            request: Request<FlightDescriptor>,
        ) -> std::result::Result<Response<FlightInfo>, Status> {
            if self.fail_schemas.load(Ordering::SeqCst) {
                return Err(Status::internal("schemas error"));
            }
            let batch = RecordBatch::try_from_iter(vec![
                (
                    "catalog_name",
                    Arc::new(StringArray::from(vec!["Zebra", "Zebra", "alpha", "orphan"]))
                        as ArrayRef,
                ),
                (
                    "db_schema_name",
                    Arc::new(StringArray::from(vec!["s2", "s1", "public", "ignored"])) as ArrayRef,
                ),
            ])
            .expect("schemas batch");
            let info = FlightInfo::new()
                .try_with_schema(batch.schema().as_ref())
                .map_err(internal_status)?
                .with_endpoint(
                    FlightEndpoint::new().with_ticket(Ticket::new(request.into_inner().cmd)),
                );
            Ok(Response::new(info))
        }

        async fn do_get_schemas(
            &self,
            _query: CommandGetDbSchemas,
            _request: Request<Ticket>,
        ) -> std::result::Result<Response<<Self as FlightService>::DoGetStream>, Status> {
            let batch = RecordBatch::try_from_iter(vec![
                (
                    "catalog_name",
                    Arc::new(StringArray::from(vec!["Zebra", "Zebra", "alpha", "orphan"]))
                        as ArrayRef,
                ),
                (
                    "db_schema_name",
                    Arc::new(StringArray::from(vec!["s2", "s1", "public", "ignored"])) as ArrayRef,
                ),
            ])
            .expect("schemas batch");
            Ok(Response::new(batches_to_stream(vec![batch])))
        }
    }

    async fn spawn_mock_server(
        service: MockFlightSql,
    ) -> (
        u16,
        tokio::sync::oneshot::Sender<()>,
        tokio::task::JoinHandle<()>,
    ) {
        let (shutdown, stop) = tokio::sync::oneshot::channel();
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let handle = tokio::spawn(async move {
            Server::builder()
                .add_service(FlightServiceServer::new(service))
                .serve_with_incoming_shutdown(TcpListenerStream(listener), async {
                    drop(stop.await);
                })
                .await
                .expect("mock FlightSQL server");
        });
        (port, shutdown, handle)
    }

    #[test]
    fn test_value_refs_to_record_batch_all_variants() -> Result<()> {
        let bytes = [1u8, 2, 3];
        let values = [
            ValueRef::Null,
            ValueRef::Bool(true),
            ValueRef::I8(-1),
            ValueRef::I16(-2),
            ValueRef::I32(-3),
            ValueRef::I64(-4),
            ValueRef::U8(1),
            ValueRef::U16(2),
            ValueRef::U32(3),
            ValueRef::U64(4),
            ValueRef::F32(1.5),
            ValueRef::F64(2.5),
            ValueRef::Str("hello"),
            ValueRef::Bytes(&bytes),
            ValueRef::I128(99),
            ValueRef::U128(100),
            ValueRef::Date(Date::constant(2024, 5, 6)),
        ];
        let batch = value_refs_to_record_batch(&values)?;
        assert_eq!(batch.num_columns(), values.len());
        assert_eq!(batch.num_rows(), 1);
        assert_eq!(batch.schema().field(0).name(), "param1");
        assert_eq!(batch.schema().field(16).name(), "param17");
        Ok(())
    }

    #[tokio::test]
    async fn test_driver_and_url_validation_errors() {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "flightsql");
        assert_eq!(DynDriver::identifier(&driver), "flightsql");
        assert!(format!("{driver:?}").contains("Driver"));

        let file_type = FileType::from_bytes(b"plain");
        assert!(!TypedDriver::supports_file_type(&driver, file_type));
        assert!(!DynDriver::supports_file_type(&driver, file_type));

        assert!(Connection::new("://invalid").await.is_err());
        assert!(Connection::new("flightsql:///no-host").await.is_err());
        assert!(
            Connection::new("flightsql://127.0.0.1:1?scheme=http")
                .await
                .is_err()
        );
        assert!(
            DynDriver::connect(&driver, "flightsql://127.0.0.1:1")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_mock_flightsql_query_execute_streaming_and_errors() -> Result<()> {
        let (port, shutdown, handle) = spawn_mock_server(MockFlightSql::default()).await;

        // Connect with valid handshake credentials via DynDriver
        let auth_url = format!("flightsql://user:pass@127.0.0.1:{port}?scheme=http");
        let dyn_conn = DynDriver::connect(&Driver, &auth_url).await?;
        assert_eq!(dyn_conn.url(), auth_url);
        drop(dyn_conn);

        // Failed handshake
        let bad_auth_url = format!("flightsql://bad:pass@127.0.0.1:{port}?scheme=http");
        assert!(Connection::new(&bad_auth_url).await.is_err());

        // Connect without credentials
        let url = format!("flightsql://127.0.0.1:{port}?scheme=http");
        let mut conn = TypedDriver::connect(&Driver, &url).await?;
        assert_eq!(conn.url(), url);
        assert!(format!("{conn:?}").contains("Connection"));

        // Execute with parameters
        let rows = conn.execute("SELECT 1", (42i32,)).await?;
        assert_eq!(rows, 2);

        // Multi-endpoint row streaming (includes empty batch skipping + 2nd endpoint do_get)
        let mut res = conn.query("MULTI_ENDPOINT", ()).await?;
        assert!(format!("{res:?}").contains("FlightSqlQueryResult"));
        assert!(res.current_row().is_none());
        assert!(res.current_batch().is_none());
        let mut vals = Vec::new();
        while let Some(row) = res.next().await? {
            vals.push(row.get::<i32>(0)?);
        }
        assert_eq!(vals, vec![10, 20, 30]);
        // Calling next() after done returns None
        assert!(res.next().await?.is_none());
        drop(res);

        // Batch streaming via next_batch
        let mut batch_res = conn.query("SELECT 1", ()).await?;
        let mut batch_rows = Vec::new();
        while let Some(batch) = batch_res.next_batch().await? {
            batch_rows.push(batch.num_rows());
        }
        assert_eq!(batch_rows, vec![2]);
        drop(batch_res);

        // Zero endpoints
        let mut empty_res = conn.query("NO_ENDPOINTS", ()).await?;
        assert!(empty_res.next().await?.is_none());
        drop(empty_res);

        // Error paths: prepare, execute, corrupt schema, stream error, second endpoint error
        assert!(conn.query("FAIL_PREPARE", ()).await.is_err());
        assert!(conn.query("FAIL_EXEC", ()).await.is_err());
        assert!(conn.query("BAD_SCHEMA", ()).await.is_err());

        let mut stream_err = conn.query("STREAM_ERROR", ()).await?;
        assert!(stream_err.next().await.is_err());
        drop(stream_err);
        let mut batch_err = conn.query("STREAM_ERROR", ()).await?;
        assert!(batch_err.next_batch().await.is_err());
        assert!(batch_err.next_batch().await?.is_none());
        drop(batch_err);

        let mut ep2_err = conn.query("SECOND_ENDPOINT_ERROR", ()).await?;
        assert!(ep2_err.next().await?.is_some());
        assert!(ep2_err.next().await.is_err());
        drop(ep2_err);

        drop(conn);
        shutdown.send(()).unwrap();
        handle.await.expect("FlightSQL server shutdown");
        Ok(())
    }

    #[tokio::test]
    async fn test_mock_flightsql_metadata_and_errors() -> Result<()> {
        let service = MockFlightSql::default();
        let fail_catalogs = Arc::clone(&service.fail_catalogs);
        let fail_schemas = Arc::clone(&service.fail_schemas);
        let (port, shutdown, handle) = spawn_mock_server(service).await;

        let url = format!("flightsql://127.0.0.1:{port}?scheme=http");
        let mut conn = Connection::new(&url).await?;

        let metadata = conn.metadata().await?;
        assert_eq!(metadata.catalogs().len(), 2);
        let current = metadata
            .current_catalog()
            .expect("expected current catalog");
        assert_eq!(current.name(), "alpha");
        assert_eq!(current.schemas().len(), 1);

        let zebra = metadata.get("Zebra").expect("expected Zebra catalog");
        let schema_names: Vec<&str> = zebra.schemas().map(rsql_driver::Schema::name).collect();
        assert_eq!(schema_names, vec!["s1", "s2"]);

        fail_schemas.store(true, Ordering::SeqCst);
        assert!(conn.metadata().await.is_err());
        fail_schemas.store(false, Ordering::SeqCst);

        fail_catalogs.store(true, Ordering::SeqCst);
        assert!(conn.metadata().await.is_err());

        drop(conn);
        shutdown.send(()).unwrap();
        handle.await.expect("FlightSQL server shutdown");
        Ok(())
    }

    #[tokio::test]
    async fn test_flightsql_cursor_state_transitions() -> Result<()> {
        use rsql_driver::TypedQueryResult;

        let service = MockFlightSql::default();
        let multi_calls = Arc::clone(&service.multi_calls);
        let (port, shutdown, handle) = spawn_mock_server(service).await;
        let url = format!("flightsql://127.0.0.1:{port}?scheme=http");
        let mut conn = TypedDriver::connect(&Driver, &url).await?;

        // MULTI_ENDPOINT yields batch 1 ([10, 20]) and batch 2 ([30]).
        let mut res = conn.query("MULTI_ENDPOINT", ()).await?;
        assert!(res.current_row().is_none());
        assert!(res.current_typed_row().is_none());
        assert!(res.current_batch().is_none());

        // Batch -> Row must advance to batch 2 without duplicating row 1 (20) of batch 1
        let batch1 = res.next_batch().await?.expect("batch 1");
        assert_eq!(batch1.num_rows(), 2);
        assert!(res.current_batch().is_some());
        assert!(res.current_row().is_none());
        assert!(res.current_typed_row().is_none());

        let row = res.next().await?.expect("row 0 of batch 2");
        assert_eq!(row.get::<i32>(0)?, 30);
        assert!(res.current_row().is_some());
        assert!(res.current_typed_row().is_some());
        assert!(res.current_batch().is_none());
        assert!(res.next().await?.is_none());
        drop(res);

        // Reset mock endpoint counter for the second MULTI_ENDPOINT query
        multi_calls.store(0, Ordering::SeqCst);

        // Row -> mid-batch next_batch must fail with Decode error, leaving unread row intact
        let mut res2 = conn.query("MULTI_ENDPOINT", ()).await?;
        let r0 = res2.next().await?.expect("row 0");
        assert_eq!(r0.get::<i32>(0)?, 10);
        assert!(res2.current_row().is_some());
        assert!(res2.current_typed_row().is_some());
        assert!(res2.current_batch().is_none());

        let err = res2
            .next_batch()
            .await
            .expect_err("mid-batch switch must fail");
        assert!(matches!(err.kind(), rsql_driver::ErrorKind::Decode(_)));

        // Unread row 1 of batch 1 is still readable, then at batch boundary next_batch yields batch 2
        let r1 = res2.next().await?.expect("row 1");
        assert_eq!(r1.get::<i32>(0)?, 20);
        let batch2 = res2.next_batch().await?.expect("batch 2");
        assert_eq!(batch2.num_rows(), 1);
        assert!(res2.current_batch().is_some());
        assert!(res2.current_row().is_none());
        assert!(res2.next_batch().await?.is_none());
        drop(res2);

        drop(conn);
        shutdown.send(()).unwrap();
        handle.await.expect("FlightSQL server shutdown");
        Ok(())
    }
}
