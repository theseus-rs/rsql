use crate::convert::{ColumnKind, decode_owned, decode_value_ref};
use rsql_driver::{
    Error, QueryResult, Result, ResultSchema, Row, TypedQueryResult, Value, ValueRef,
};
use serde::Deserialize;
use serde_json::Value as JsonValue;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

#[derive(Debug, Deserialize)]
pub(crate) struct StatementStatus {
    pub(crate) state: String,
    pub(crate) error: Option<ServiceError>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ServiceError {
    pub(crate) error_code: Option<String>,
    pub(crate) message: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct ColumnInfoPayload {
    pub(crate) name: String,
    pub(crate) type_name: Option<String>,
    pub(crate) type_text: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ManifestSchema {
    #[serde(default)]
    pub(crate) columns: Vec<ColumnInfoPayload>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResultManifest {
    pub(crate) schema: Option<ManifestSchema>,
    pub(crate) total_chunk_count: Option<u64>,
    pub(crate) total_row_count: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResultData {
    #[serde(default)]
    pub(crate) data_array: Vec<Vec<JsonValue>>,
    pub(crate) next_chunk_index: Option<u64>,
    #[serde(default)]
    pub(crate) columns: Vec<ColumnInfoPayload>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct StatementResponse {
    pub(crate) statement_id: Option<String>,
    pub(crate) status: StatementStatus,
    pub(crate) manifest: Option<ResultManifest>,
    pub(crate) result: Option<ResultData>,
}

impl StatementResponse {
    pub(crate) fn check_status_error(&self) -> Result<()> {
        match self.status.state.as_str() {
            "FAILED" | "CANCELED" | "CLOSED" => {
                let message = self.status.error.as_ref().map_or_else(
                    || {
                        format!(
                            "Databricks statement ended with state {}",
                            self.status.state
                        )
                    },
                    |err| match (&err.error_code, &err.message) {
                        (Some(code), Some(msg)) => format!("{code}: {msg}"),
                        (None, Some(msg)) => msg.clone(),
                        (Some(code), None) => code.clone(),
                        (None, None) => {
                            format!(
                                "Databricks statement ended with state {}",
                                self.status.state
                            )
                        }
                    },
                );
                Err(Error::io(message))
            }
            _ => Ok(()),
        }
    }
}

/// Active Databricks row supporting zero-copy scalar borrowing and lazy owned caching for
/// `BINARY`, `ARRAY`, `MAP`, and `STRUCT` cells.
#[derive(Debug)]
pub struct DatabricksRow {
    schema: Arc<ResultSchema>,
    column_kinds: Arc<[ColumnKind]>,
    values: Vec<JsonValue>,
    extras: OnceLock<Vec<OnceLock<Option<Value>>>>,
}

impl DatabricksRow {
    const fn new(
        schema: Arc<ResultSchema>,
        column_kinds: Arc<[ColumnKind]>,
        values: Vec<JsonValue>,
    ) -> Self {
        Self {
            schema,
            column_kinds,
            values,
            extras: OnceLock::new(),
        }
    }

    fn replace_values(&mut self, values: Vec<JsonValue>) {
        self.values = values;
        if let Some(slots) = self.extras.get_mut() {
            for slot in slots {
                drop(slot.take());
            }
        }
    }
}

impl Row for DatabricksRow {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn len(&self) -> usize {
        self.column_kinds.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let Some(&kind) = self.column_kinds.get(index) else {
            return Err(Error::decode(format!("column index {index} out of bounds")));
        };
        if let Some(slots) = self.extras.get()
            && let Some(slot) = slots.get(index)
            && let Some(cached) = slot.get()
        {
            return Ok(cached.as_ref().map_or(ValueRef::Null, Value::as_ref));
        }
        let Some(value) = self.values.get(index) else {
            return Ok(ValueRef::Null);
        };
        if value.is_null() {
            return Ok(ValueRef::Null);
        }
        if kind.needs_owned_cache() {
            let owned = decode_owned(kind, value)?;
            let slots = self.extras.get_or_init(|| {
                let mut vec = Vec::with_capacity(self.column_kinds.len());
                vec.resize_with(self.column_kinds.len(), OnceLock::new);
                vec
            });
            let slot = slots
                .get(index)
                .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))?;
            let stored = slot.get_or_init(|| Some(owned));
            return Ok(stored.as_ref().map_or(ValueRef::Null, Value::as_ref));
        }
        decode_value_ref(kind, value)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ChunkClient {
    pub(crate) client: reqwest::Client,
    pub(crate) base_url: String,
    pub(crate) token: Option<String>,
}

impl ChunkClient {
    pub(crate) async fn fetch_chunk(
        self,
        statement_id: String,
        chunk_index: u64,
    ) -> Result<ResultData> {
        let url = format!(
            "{}/api/2.0/sql/statements/{statement_id}/result/chunks/{chunk_index}",
            self.base_url
        );
        let mut request = self.client.get(&url);
        if let Some(token) = &self.token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let response = request.send().await.map_err(Error::io_from)?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(Error::io(format!("Databricks HTTP {status}: {body}")));
        }
        response
            .json::<ResultData>()
            .await
            .map_err(|error| Error::io(format!("failed to parse Databricks chunk: {error}")))
    }
}

type ChunkFuture = Pin<Box<dyn Future<Output = Result<(Vec<Vec<JsonValue>>, Option<u64>)>> + Send>>;

/// Streaming Databricks query result that fetches subsequent inline result chunks lazily on demand.
pub struct DatabricksQueryResult {
    schema: Arc<ResultSchema>,
    column_kinds: Arc<[ColumnKind]>,
    chunk_client: ChunkClient,
    statement_id: Option<String>,
    next_chunk_index: Option<u64>,
    total_chunk_count: u64,
    pending_rows: VecDeque<Vec<JsonValue>>,
    in_flight: Option<ChunkFuture>,
    current: Option<DatabricksRow>,
    done: bool,
}

impl std::fmt::Debug for DatabricksQueryResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DatabricksQueryResult")
            .field("schema", &self.schema)
            .field("pending_rows", &self.pending_rows.len())
            .field("next_chunk_index", &self.next_chunk_index)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl DatabricksQueryResult {
    pub(crate) fn new(
        schema: Arc<ResultSchema>,
        column_kinds: Vec<ColumnKind>,
        chunk_client: ChunkClient,
        statement_id: Option<String>,
        initial_rows: Vec<Vec<JsonValue>>,
        next_chunk_index: Option<u64>,
        total_chunk_count: u64,
    ) -> Self {
        Self {
            schema,
            column_kinds: Arc::from(column_kinds),
            chunk_client,
            statement_id,
            next_chunk_index,
            total_chunk_count,
            pending_rows: VecDeque::from(initial_rows),
            in_flight: None,
            current: None,
            done: false,
        }
    }
}

impl QueryResult for DatabricksQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(Ok(false));
        }

        loop {
            if let Some(row_values) = this.pending_rows.pop_front() {
                if let Some(current) = this.current.as_mut() {
                    current.replace_values(row_values);
                } else {
                    this.current = Some(DatabricksRow::new(
                        Arc::clone(&this.schema),
                        Arc::clone(&this.column_kinds),
                        row_values,
                    ));
                }
                return Poll::Ready(Ok(true));
            }

            let fut = if let Some(fut) = this.in_flight.as_mut() {
                fut
            } else {
                let (Some(statement_id), Some(chunk_index)) =
                    (this.statement_id.clone(), this.next_chunk_index.take())
                else {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Ok(false));
                };
                if this.total_chunk_count > 0 && chunk_index >= this.total_chunk_count {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Ok(false));
                }
                let chunk_client = this.chunk_client.clone();
                let total = this.total_chunk_count;
                this.in_flight.insert(Box::pin(async move {
                    let chunk = chunk_client.fetch_chunk(statement_id, chunk_index).await?;
                    let next = chunk.next_chunk_index.or_else(|| {
                        let candidate = chunk_index + 1;
                        (candidate < total).then_some(candidate)
                    });
                    Ok((chunk.data_array, next))
                }))
            };

            match fut.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => {
                    this.in_flight = None;
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Err(error));
                }
                Poll::Ready(Ok((rows, next_idx))) => {
                    this.in_flight = None;
                    this.next_chunk_index = next_idx;
                    this.pending_rows = VecDeque::from(rows);
                }
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.current.as_ref().map(|row| row as &dyn Row)
    }
}

impl TypedQueryResult for DatabricksQueryResult {
    type Row<'r>
        = DatabricksRow
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&DatabricksRow> {
        self.current.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{ColumnInfo, DataType, QueryResultExt, RowExt};
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn test_databricks_row_scalar_and_cached_complex() -> Result<()> {
        let schema = ResultSchema::new(vec![
            ColumnInfo::with_type("id", DataType::I64, "BIGINT", None),
            ColumnInfo::with_type("payload", DataType::Bytes, "BINARY", None),
            ColumnInfo::with_type("opt", DataType::Str, "STRING", None),
        ]);
        let kinds = Arc::from(vec![
            ColumnKind::Long,
            ColumnKind::Binary,
            ColumnKind::String,
        ]);

        let mut row = DatabricksRow::new(schema, kinds, vec![json!("7"), json!("aGk=")]);
        assert_eq!(row.schema().len(), 3);
        assert_eq!(row.len(), 3);
        assert_eq!(row.get::<i64>(0)?, 7);
        assert_eq!(row.get_ref(1)?.into_owned(), Value::Bytes(b"hi".to_vec()));
        // Cache hit on second read
        assert_eq!(row.get_ref(1)?.into_owned(), Value::Bytes(b"hi".to_vec()));
        assert_eq!(row.get_ref(2)?, ValueRef::Null);
        assert!(row.get_ref(99).is_err());

        row.replace_values(vec![json!("8"), json!("eW8="), json!("ok")]);
        assert_eq!(row.get::<i64>(0)?, 8);
        assert_eq!(row.get_ref(1)?.into_owned(), Value::Bytes(b"yo".to_vec()));
        assert_eq!(row.get::<&str>(2)?, "ok");
        // A shorter cache must fail cleanly instead of indexing past the last slot.
        row.extras.get_mut().expect("populated cache").clear();
        assert!(row.get_ref(1).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_databricks_query_result_chunk_streaming_and_errors() -> Result<()> {
        let mock = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/api/2.0/sql/statements/stmt1/result/chunks/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data_array": [["2"], ["3"]]
            })))
            .mount(&mock)
            .await;

        Mock::given(method("GET"))
            .and(path("/api/2.0/sql/statements/stmt_err/result/chunks/1"))
            .respond_with(ResponseTemplate::new(500).set_body_string("chunk error"))
            .mount(&mock)
            .await;

        let schema = ResultSchema::from_names(["id"]);
        let chunk_client = ChunkClient {
            client: reqwest::Client::new(),
            base_url: mock.uri(),
            token: Some("tok".to_string()),
        };

        let mut qr = DatabricksQueryResult::new(
            Arc::clone(&schema),
            vec![ColumnKind::Long],
            chunk_client.clone(),
            Some("stmt1".to_string()),
            vec![vec![json!("1")]],
            Some(1),
            2,
        );
        assert!(format!("{qr:?}").contains("DatabricksQueryResult"));
        assert!(qr.current_row().is_none());

        let mut out = Vec::new();
        while let Some(row) = qr.next().await? {
            out.push(row.get::<i64>(0)?);
        }
        assert_eq!(out, vec![1, 2, 3]);
        assert!(qr.next().await?.is_none());

        let mut failing = DatabricksQueryResult::new(
            schema,
            vec![ColumnKind::Long],
            chunk_client,
            Some("stmt_err".to_string()),
            Vec::new(),
            Some(1),
            2,
        );
        assert!(failing.next().await.is_err());
        assert!(failing.next().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_status_errors_and_chunk_edge_cases() -> Result<()> {
        for (state, error, expected) in [
            (
                "CANCELED",
                None,
                "Databricks statement ended with state CANCELED",
            ),
            (
                "FAILED",
                Some(ServiceError {
                    error_code: None,
                    message: Some("msg only".to_string()),
                }),
                "msg only",
            ),
            (
                "FAILED",
                Some(ServiceError {
                    error_code: Some("CODE_ONLY".to_string()),
                    message: None,
                }),
                "CODE_ONLY",
            ),
            (
                "CLOSED",
                Some(ServiceError {
                    error_code: None,
                    message: None,
                }),
                "Databricks statement ended with state CLOSED",
            ),
        ] {
            let resp = StatementResponse {
                statement_id: None,
                status: StatementStatus {
                    state: state.to_string(),
                    error,
                },
                manifest: None,
                result: None,
            };
            assert_eq!(
                resp.check_status_error()
                    .expect_err("expected status error")
                    .to_string(),
                expected
            );
        }

        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/2.0/sql/statements/s_bad/result/chunks/1"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{not-json"))
            .mount(&mock)
            .await;

        let chunk_client = ChunkClient {
            client: reqwest::Client::new(),
            base_url: mock.uri(),
            token: None,
        };
        assert!(
            chunk_client
                .clone()
                .fetch_chunk("s_bad".to_string(), 1)
                .await
                .is_err()
        );

        // chunk_index >= total_chunk_count stops cleanly without issuing a request
        let mut past_end = DatabricksQueryResult::new(
            ResultSchema::from_names(["id"]),
            vec![ColumnKind::Long],
            chunk_client,
            Some("s1".to_string()),
            Vec::new(),
            Some(2),
            2,
        );
        assert!(past_end.next().await?.is_none());
        assert!(past_end.next().await?.is_none());
        Ok(())
    }
}
