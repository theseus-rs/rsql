use crate::metadata;
use crate::results::{FlightSqlQueryResult, arrow_to_rsql_data_type};
use arrow_array::{
    ArrayRef, BinaryArray, BooleanArray, Date32Array, Decimal128Array, FixedSizeBinaryArray,
    Float32Array, Float64Array, Int8Array, Int16Array, Int32Array, Int64Array, RecordBatch,
    StringArray, Time64NanosecondArray, TimestampMicrosecondArray, TimestampNanosecondArray,
    UInt8Array, UInt16Array, UInt32Array, UInt64Array, new_null_array,
};
use arrow_flight::flight_service_client::FlightServiceClient;
use arrow_flight::sql::client::{FlightSqlServiceClient, PreparedStatement};
use arrow_flight::{FlightInfo, Ticket};
use arrow_schema::{DataType as ArrowDataType, Field as ArrowField, Schema as ArrowSchema};
use file_type::FileType;
use jiff::civil::{Date, DateTime};
use rsql_driver::{
    ColumnInfo, Error, Metadata, Result, ResultSchema, TypedConnection, TypedDriver, ValueRef,
    percent_decode, redact_url, validate_http_scheme,
};
use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use tonic::transport::Channel;
use url::Url;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const EPOCH_DATE: Date = Date::constant(1970, 1, 1);
const EPOCH_DATETIME: DateTime = DateTime::constant(1970, 1, 1, 0, 0, 0, 0);

struct PreparedStatementGuard(Option<PreparedStatement<Channel>>);

impl PreparedStatementGuard {
    const fn new(stmt: PreparedStatement<Channel>) -> Self {
        Self(Some(stmt))
    }

    const fn as_mut(&mut self) -> Option<&mut PreparedStatement<Channel>> {
        self.0.as_mut()
    }

    const fn take(&mut self) -> Option<PreparedStatement<Channel>> {
        self.0.take()
    }

    async fn close_now(mut self) {
        if let Some(stmt) = self.0.take() {
            drop(stmt.close().await);
        }
    }
}

impl Drop for PreparedStatementGuard {
    fn drop(&mut self) {
        if let Some(stmt) = self.0.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            drop(handle.spawn(async move {
                drop(stmt.close().await);
            }));
        }
    }
}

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

pub struct Connection {
    url: String,
    client: FlightSqlServiceClient<Channel>,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .finish_non_exhaustive()
    }
}

impl Connection {
    /// Creates a new connection to the `FlightSQL` database.
    ///
    /// # Errors
    /// if the connection to the database fails.
    pub async fn new(url: &str) -> Result<Self> {
        let parsed_url = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        let parameters: HashMap<String, String> = parsed_url.query_pairs().into_owned().collect();
        let scheme =
            validate_http_scheme(parameters.get("scheme").map_or("https", String::as_str))?;
        let host = parsed_url
            .host_str()
            .ok_or_else(|| Error::invalid_url("Missing host"))?;
        let port = parsed_url.port().unwrap_or(31337);
        let connection_url = format!("{scheme}://{host}:{port}");
        let endpoint = Channel::from_shared(connection_url)
            .map_err(Error::io_from)?
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT);
        let endpoint = configure_tls(endpoint, scheme)?;
        let channel = endpoint.connect().await.map_err(Error::connection_from)?;
        let service_client = FlightServiceClient::new(channel);
        let mut client = FlightSqlServiceClient::new_from_inner(service_client);
        let username = percent_decode(parsed_url.username());
        let has_password = parsed_url.password().is_some();
        let password = parsed_url
            .password()
            .map_or_else(String::new, |pw| percent_decode(pw).into_owned());

        if !username.is_empty() || has_password {
            let _ = client
                .handshake(&username, &password)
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

#[cfg(any(
    feature = "tls-native-tls",
    feature = "tls-rustls-aws-lc-rs",
    feature = "tls-rustls-ring"
))]
fn configure_tls(
    endpoint: tonic::transport::Endpoint,
    scheme: &str,
) -> Result<tonic::transport::Endpoint> {
    if scheme == "https" {
        let tls_config = tonic::transport::ClientTlsConfig::new().with_enabled_roots();
        endpoint
            .tls_config(tls_config)
            .map_err(|error| Error::connection(error.to_string()))
    } else {
        Ok(endpoint)
    }
}

#[cfg(not(any(
    feature = "tls-native-tls",
    feature = "tls-rustls-aws-lc-rs",
    feature = "tls-rustls-ring"
)))]
fn configure_tls(
    endpoint: tonic::transport::Endpoint,
    scheme: &str,
) -> Result<tonic::transport::Endpoint> {
    if scheme == "https" {
        return Err(Error::connection(
            "TLS requested (scheme=https) but rsql_driver_flightsql was compiled without a TLS feature; enable tls-native-tls, tls-rustls-aws-lc-rs, or tls-rustls-ring",
        ));
    }
    Ok(endpoint)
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
        if params.is_empty() {
            match self.client.execute_update(sql.to_string(), None).await {
                Ok(rows) => return Ok(u64::try_from(rows).unwrap_or(0)),
                Err(error) if is_flight_unimplemented(&error) => {}
                Err(error) => return Err(Error::io(error.to_string())),
            }
        }

        let statement = self
            .client
            .prepare(sql.to_string(), None)
            .await
            .map_err(|error| Error::io(error.to_string()))?;
        let mut guard = PreparedStatementGuard::new(statement);
        if !params.is_empty() {
            let stmt = guard
                .as_mut()
                .ok_or_else(|| Error::io("missing prepared statement"))?;
            let param_schema = stmt.parameter_schema().ok();
            let batch = value_refs_to_record_batch_with_schema(params, param_schema)?;
            if let Err(error) = stmt.set_parameters(batch) {
                guard.close_now().await;
                return Err(Error::io(error.to_string()));
            }
        }
        let update_result = match guard.as_mut() {
            Some(stmt) => stmt.execute_update().await,
            None => return Err(Error::io("missing prepared statement")),
        };
        guard.close_now().await;
        let rows = update_result.map_err(|error| Error::io(error.to_string()))?;
        Ok(u64::try_from(rows).unwrap_or(0))
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        if params.is_empty() {
            match self.client.execute(sql.to_string(), None).await {
                Ok(flight_info) => {
                    return convert_flight_info_to_query_result(&mut self.client, flight_info)
                        .await;
                }
                Err(error) if is_flight_unimplemented(&error) => {}
                Err(error) => return Err(Error::io(error.to_string())),
            }
        }

        let statement = self
            .client
            .prepare(sql.to_string(), None)
            .await
            .map_err(Error::io_from)?;
        let mut guard = PreparedStatementGuard::new(statement);
        if !params.is_empty() {
            let stmt = guard
                .as_mut()
                .ok_or_else(|| Error::io("missing prepared statement"))?;
            let param_schema = stmt.parameter_schema().ok();
            let batch = value_refs_to_record_batch_with_schema(params, param_schema)?;
            if let Err(error) = stmt.set_parameters(batch) {
                guard.close_now().await;
                return Err(Error::io(error.to_string()));
            }
        }
        let flight_info = match guard.as_mut() {
            Some(stmt) => match stmt.execute().await {
                Ok(info) => info,
                Err(error) => {
                    guard.close_now().await;
                    return Err(Error::io(error.to_string()));
                }
            },
            None => return Err(Error::io("missing prepared statement")),
        };
        let statement = guard.take();
        convert_flight_info_to_query_result_with_stmt(&mut self.client, flight_info, statement)
            .await
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = metadata::get_metadata(self).await?;
        Ok(Arc::new(metadata))
    }
}

fn is_flight_unimplemented(error: &impl fmt::Display) -> bool {
    let msg = error.to_string();
    msg.contains("Operation is not implemented") || msg.contains("Unimplemented")
}

#[cfg(test)]
fn value_refs_to_record_batch(values: &[ValueRef<'_>]) -> Result<RecordBatch> {
    value_refs_to_record_batch_with_schema(values, None)
}

#[expect(
    clippy::too_many_lines,
    reason = "maps every ValueRef variant and target Arrow schema field type"
)]
fn value_refs_to_record_batch_with_schema(
    values: &[ValueRef<'_>],
    param_schema: Option<&ArrowSchema>,
) -> Result<RecordBatch> {
    let mut fields = Vec::with_capacity(values.len());
    let mut arrays = Vec::with_capacity(values.len());

    for (i, value) in values.iter().enumerate() {
        let target_field = param_schema
            .and_then(|s| s.fields().get(i))
            .map(Arc::as_ref);
        let name = target_field.map_or_else(|| format!("param{}", i + 1), |f| f.name().clone());
        let array: ArrayRef = match value {
            ValueRef::Null => {
                if let Some(field) = target_field {
                    new_null_array(field.data_type(), 1)
                } else {
                    Arc::new(StringArray::from(vec![None::<&str>]))
                }
            }
            ValueRef::Bool(v) => Arc::new(BooleanArray::from(vec![*v])),
            ValueRef::I8(v) => Arc::new(Int8Array::from(vec![*v])),
            ValueRef::I16(v) => Arc::new(Int16Array::from(vec![*v])),
            ValueRef::I32(v) => Arc::new(Int32Array::from(vec![*v])),
            ValueRef::I64(v) => Arc::new(Int64Array::from(vec![*v])),
            ValueRef::I128(v) => {
                if v.unsigned_abs().to_string().len() <= 38 {
                    let dec = Decimal128Array::from(vec![*v])
                        .with_precision_and_scale(38, 0)
                        .map_err(|error| Error::conversion(error.to_string()))?;
                    Arc::new(dec)
                } else {
                    let s = v.to_string();
                    Arc::new(StringArray::from(vec![s.as_str()]))
                }
            }
            ValueRef::U8(v) => Arc::new(UInt8Array::from(vec![*v])),
            ValueRef::U16(v) => Arc::new(UInt16Array::from(vec![*v])),
            ValueRef::U32(v) => Arc::new(UInt32Array::from(vec![*v])),
            ValueRef::U64(v) => Arc::new(UInt64Array::from(vec![*v])),
            ValueRef::U128(v) => {
                if let Ok(signed) = i128::try_from(*v)
                    && signed.unsigned_abs().to_string().len() <= 38
                {
                    let dec = Decimal128Array::from(vec![signed])
                        .with_precision_and_scale(38, 0)
                        .map_err(|error| Error::conversion(error.to_string()))?;
                    Arc::new(dec)
                } else {
                    let s = v.to_string();
                    Arc::new(StringArray::from(vec![s.as_str()]))
                }
            }
            ValueRef::F32(v) => Arc::new(Float32Array::from(vec![*v])),
            ValueRef::F64(v) => Arc::new(Float64Array::from(vec![*v])),
            ValueRef::Decimal(v) => {
                let scale = i8::try_from(v.scale())
                    .map_err(|error| Error::conversion(error.to_string()))?;
                let digits =
                    u8::try_from(v.mantissa().unsigned_abs().to_string().len()).unwrap_or(38);
                let precision = digits
                    .max(u8::try_from(v.scale()).unwrap_or(0))
                    .clamp(1, 38);
                let dec = Decimal128Array::from(vec![v.mantissa()])
                    .with_precision_and_scale(precision, scale)
                    .map_err(|error| Error::conversion(error.to_string()))?;
                Arc::new(dec)
            }
            ValueRef::Str(v) | ValueRef::Json(v) => Arc::new(StringArray::from(vec![*v])),
            ValueRef::Bytes(v) => Arc::new(BinaryArray::from_vec(vec![*v])),
            ValueRef::Date(d) => {
                let days = i32::try_from(d.duration_since(EPOCH_DATE).as_hours() / 24)
                    .map_err(|error| Error::conversion(error.to_string()))?;
                Arc::new(Date32Array::from(vec![days]))
            }
            ValueRef::Time(t) => {
                let nanos = i64::from(t.hour()) * 3_600_000_000_000
                    + i64::from(t.minute()) * 60_000_000_000
                    + i64::from(t.second()) * 1_000_000_000
                    + i64::from(t.subsec_nanosecond());
                Arc::new(Time64NanosecondArray::from(vec![nanos]))
            }
            ValueRef::DateTime(dt) => {
                let dur = dt.duration_since(EPOCH_DATETIME);
                if let Ok(nanos) = i64::try_from(dur.as_nanos()) {
                    Arc::new(TimestampNanosecondArray::from(vec![nanos]))
                } else {
                    let micros = i64::try_from(dur.as_micros())
                        .map_err(|error| Error::conversion(error.to_string()))?;
                    Arc::new(TimestampMicrosecondArray::from(vec![micros]))
                }
            }
            ValueRef::Timestamp(ts) => {
                if let Ok(nanos) = i64::try_from(ts.as_nanosecond()) {
                    Arc::new(TimestampNanosecondArray::from(vec![nanos]).with_timezone("UTC"))
                } else {
                    let micros = ts.as_microsecond();
                    Arc::new(TimestampMicrosecondArray::from(vec![micros]).with_timezone("UTC"))
                }
            }
            ValueRef::Uuid(u) => {
                if matches!(
                    target_field.map(ArrowField::data_type),
                    Some(ArrowDataType::FixedSizeBinary(16))
                ) {
                    let arr = FixedSizeBinaryArray::try_from_iter(std::iter::once(u.as_bytes()))
                        .map_err(|error| Error::conversion(error.to_string()))?;
                    Arc::new(arr)
                } else {
                    let s = u.to_string();
                    Arc::new(StringArray::from(vec![s.as_str()]))
                }
            }
            _ => {
                let s = value.to_string();
                Arc::new(StringArray::from(vec![s.as_str()]))
            }
        };
        fields.push(ArrowField::new(name, array.data_type().clone(), true));
        arrays.push(array);
    }
    let schema = Arc::new(ArrowSchema::new(fields));
    RecordBatch::try_new(schema, arrays).map_err(Error::io_from)
}

/// Converts a `FlightInfo` object to a streaming [`FlightSqlQueryResult`] that lazily streams
/// `RecordBatch`es across all endpoints without buffering.
pub(crate) async fn convert_flight_info_to_query_result(
    client: &mut FlightSqlServiceClient<Channel>,
    flight_info: FlightInfo,
) -> Result<FlightSqlQueryResult> {
    convert_flight_info_to_query_result_with_stmt(client, flight_info, None).await
}

fn arrow_schema_to_result_schema(arrow_schema: &ArrowSchema) -> Arc<ResultSchema> {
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
    ResultSchema::new(columns)
}

async fn convert_flight_info_to_query_result_with_stmt(
    client: &mut FlightSqlServiceClient<Channel>,
    mut flight_info: FlightInfo,
    prepared_statement: Option<PreparedStatement<Channel>>,
) -> Result<FlightSqlQueryResult> {
    use futures_util::TryStreamExt;

    let endpoints = std::mem::take(&mut flight_info.endpoint);
    for endpoint in &endpoints {
        if !endpoint.location.is_empty()
            && !endpoint
                .location
                .iter()
                .any(|loc| loc.uri == "arrow-flight-reuse-connection://?")
        {
            if let Some(stmt) = prepared_statement {
                drop(stmt.close().await);
            }
            let uri = endpoint
                .location
                .first()
                .map_or("<unknown>", |loc| loc.uri.as_str());
            return Err(Error::io(format!(
                "FlightSQL endpoint specifies unsupported external location redirect '{uri}'"
            )));
        }
    }

    let mut tickets: VecDeque<Ticket> = endpoints
        .into_iter()
        .filter_map(|endpoint| endpoint.ticket)
        .collect();

    let mut first_stream = if let Some(ticket) = tickets.pop_front() {
        match client.do_get(ticket).await {
            Ok(stream) => Some(stream),
            Err(error) => {
                if let Some(stmt) = prepared_statement {
                    drop(stmt.close().await);
                }
                return Err(Error::io(error.to_string()));
            }
        }
    } else {
        None
    };

    let mut prefetched_batch: Option<RecordBatch> = None;
    let schema = if flight_info.schema.is_empty() {
        if let Some(stream) = first_stream.as_mut() {
            match stream.try_next().await {
                Ok(Some(batch)) => {
                    let s = arrow_schema_to_result_schema(batch.schema().as_ref());
                    prefetched_batch = Some(batch);
                    s
                }
                Ok(None) => stream.schema().map_or_else(ResultSchema::empty, |s| {
                    arrow_schema_to_result_schema(s.as_ref())
                }),
                Err(error) => {
                    if let Some(stmt) = prepared_statement {
                        drop(stmt.close().await);
                    }
                    return Err(Error::io(error.to_string()));
                }
            }
        } else {
            ResultSchema::empty()
        }
    } else {
        let arrow_schema = match flight_info.try_decode_schema() {
            Ok(schema) => schema,
            Err(error) => {
                if let Some(stmt) = prepared_statement {
                    drop(stmt.close().await);
                }
                return Err(Error::io(error.to_string()));
            }
        };
        arrow_schema_to_result_schema(&arrow_schema)
    };

    Ok(FlightSqlQueryResult::with_prefetched_batch(
        schema,
        client.clone(),
        first_stream,
        prefetched_batch,
        tickets,
        prepared_statement,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_flight::encode::FlightDataEncoderBuilder;
    use arrow_flight::flight_service_server::{FlightService, FlightServiceServer};
    use arrow_flight::sql::server::{FlightSqlService, PeekableFlightDataStream};
    use arrow_flight::sql::{
        ActionClosePreparedStatementRequest, ActionCreatePreparedStatementRequest,
        ActionCreatePreparedStatementResult, CommandGetCatalogs, CommandGetDbSchemas,
        CommandPreparedStatementQuery, CommandPreparedStatementUpdate,
        DoPutPreparedStatementResult,
    };
    use arrow_flight::{
        Action, FlightDescriptor, FlightEndpoint, HandshakeRequest, HandshakeResponse,
    };
    use futures_util::{Stream, TryStreamExt};
    use rsql_driver::{
        Driver as DynDriver, QueryResult, QueryResultExt, RowExt, TypedConnectionExt,
    };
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
        update_calls: Arc<AtomicUsize>,
        close_calls: Arc<AtomicUsize>,
        last_auth_header: Arc<std::sync::Mutex<Option<String>>>,
    }

    fn make_int_batch(vals: Vec<i32>) -> RecordBatch {
        RecordBatch::try_from_iter(vec![("id", Arc::new(Int32Array::from(vals)) as ArrayRef)])
            .expect("batch")
    }

    fn internal_status(error: impl fmt::Display) -> Status {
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
            if let Ok(mut guard) = self.last_auth_header.lock() {
                *guard = Some(auth.to_string());
            }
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

        async fn do_put_prepared_statement_update(
            &self,
            _query: CommandPreparedStatementUpdate,
            request: Request<PeekableFlightDataStream>,
        ) -> std::result::Result<i64, Status> {
            let _ = request
                .into_inner()
                .into_inner()
                .try_collect::<Vec<_>>()
                .await?;
            self.update_calls.fetch_add(1, Ordering::SeqCst);
            Ok(3)
        }

        async fn do_action_close_prepared_statement(
            &self,
            _query: ActionClosePreparedStatementRequest,
            _request: Request<Action>,
        ) -> std::result::Result<(), Status> {
            self.close_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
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
            Connection::new("flightsql://127.0.0.1:1?scheme=ftp")
                .await
                .is_err()
        );
        assert!(
            Connection::new("flightsql://127.0.0.1:1?scheme=http://evil.com#")
                .await
                .is_err()
        );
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
        let service = MockFlightSql::default();
        let update_calls = Arc::clone(&service.update_calls);
        let close_calls = Arc::clone(&service.close_calls);
        let last_auth = Arc::clone(&service.last_auth_header);
        let (port, shutdown, handle) = spawn_mock_server(service).await;

        // Default scheme is https; connecting to a plaintext server must NOT silently downgrade
        let https_url = format!("flightsql://user:secretpass@127.0.0.1:{port}");
        assert!(Connection::new(&https_url).await.is_err());

        // Percent-encoded credentials are decoded before Basic auth handshake, and redacted in Debug
        let encoded_auth_url =
            format!("flightsql://user%40org:p%40ss%2Fw%2Bord@127.0.0.1:{port}?scheme=http");
        let auth_conn = Connection::new(&encoded_auth_url).await?;
        let debug_str = format!("{auth_conn:?}");
        assert!(debug_str.contains("Connection"));
        assert!(!debug_str.contains("p%40ss"));
        assert!(!debug_str.contains("p@ss"));
        assert!(!debug_str.contains("mock-token"));
        let recorded = last_auth.lock().expect("lock").clone().unwrap_or_default();
        // Base64("user@org:p@ss/w+ord") == "dXNlckBvcmc6cEBzcy93K29yZA=="
        assert_eq!(recorded, "Basic dXNlckBvcmc6cEBzcy93K29yZA==");
        drop(auth_conn);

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

        // Execute with parameters uses execute_update() and closes prepared statement
        let rows = conn.execute("UPDATE t SET x = ?", (42i32,)).await?;
        assert_eq!(rows, 3);
        assert_eq!(update_calls.load(Ordering::SeqCst), 1);
        assert_eq!(close_calls.load(Ordering::SeqCst), 1);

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
        // Calling next() after done returns None, and prepared statement was closed
        assert!(res.next().await?.is_none());
        assert_eq!(close_calls.load(Ordering::SeqCst), 2);
        drop(res);

        // Batch streaming via next_batch
        let mut batch_res = conn.query("SELECT 1", ()).await?;
        let mut batch_rows = Vec::new();
        while let Some(batch) = batch_res.next_batch().await? {
            batch_rows.push(batch.num_rows());
        }
        assert_eq!(batch_rows, vec![2]);
        assert_eq!(close_calls.load(Ordering::SeqCst), 3);
        drop(batch_res);

        // Zero endpoints
        let mut empty_res = conn.query("NO_ENDPOINTS", ()).await?;
        assert!(empty_res.next().await?.is_none());
        assert_eq!(close_calls.load(Ordering::SeqCst), 4);
        drop(empty_res);

        // Error paths: prepare, execute, corrupt schema, stream error, second endpoint error
        assert!(conn.query("FAIL_PREPARE", ()).await.is_err());
        assert!(conn.query("FAIL_EXEC", ()).await.is_err());
        assert_eq!(close_calls.load(Ordering::SeqCst), 5);
        assert!(conn.query("BAD_SCHEMA", ()).await.is_err());
        assert_eq!(close_calls.load(Ordering::SeqCst), 6);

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
