use crate::config::Config;
use crate::convert::{ColumnKind, convert_to_named_placeholders, to_statement_parameters};
use crate::metadata;
use crate::results::{ChunkClient, DatabricksQueryResult, StatementResponse};
use file_type::FileType;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use rsql_driver::{
    ColumnInfo, Error, Metadata, Result, ResultSchema, TypedConnection, TypedDriver, ValueRef,
    redact_url,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value as JsonValue};
use sqlparser::dialect::{DatabricksDialect, Dialect};
use std::fmt;
use std::future::{Future, ready};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const INITIAL_POLL_BACKOFF: Duration = Duration::from_millis(200);
const MAX_POLL_BACKOFF: Duration = Duration::from_secs(2);
const DEFAULT_POLL_TIMEOUT: Duration = Duration::from_secs(300);

const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub(crate) fn encode_path_segment(segment: &str) -> String {
    utf8_percent_encode(segment, PATH_SEGMENT_ENCODE_SET).to_string()
}

pub(crate) fn format_reqwest_error(error: reqwest::Error) -> String {
    let redacted = error.url().map(|url| redact_url(url.as_str()));
    let base = error.without_url();
    match redacted {
        Some(url) => format!("{base} for url ({url})"),
        None => base.to_string(),
    }
}

pub(crate) fn sensitive_bearer_header(token: &str) -> Result<HeaderValue> {
    let mut val = HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|error| Error::conversion(error.to_string()))?;
    val.set_sensitive(true);
    Ok(val)
}

#[cfg(all(feature = "tls-rustls-ring", not(target_family = "wasm")))]
#[expect(
    deprecated,
    reason = "tls-rustls-ring explicitly selects the ring crypto provider"
)]
pub(crate) fn install_rustls_ring_provider() {
    let _install_result = rustls::crypto::ring::default_provider().install_default();
}

#[cfg(test)]
pub(crate) fn test_http_client() -> reqwest::Client {
    #[cfg(all(feature = "tls-rustls-ring", not(target_family = "wasm")))]
    install_rustls_ring_provider();
    reqwest::Client::new()
}

pub(crate) const MAX_RESPONSE_BODY_BYTES: usize = 128 * 1024 * 1024;
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 256 * 1024;

pub(crate) async fn read_bounded_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if let Some(len) = response.content_length()
        && usize::try_from(len).is_ok_and(|n| n > max_bytes)
    {
        return Err(Error::io(format!(
            "Databricks HTTP response exceeds maximum allowed size of {max_bytes} bytes"
        )));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| Error::io(format_reqwest_error(error)))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(Error::io(format!(
                "Databricks HTTP response exceeds maximum allowed size of {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub(crate) async fn read_bounded_error_text(mut response: reqwest::Response) -> String {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        if let Some(slice) = chunk.get(..take) {
            buf.extend_from_slice(slice);
        }
        if buf.len() >= MAX_ERROR_BODY_BYTES {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

pub(crate) async fn read_bounded_json<T: DeserializeOwned>(
    response: reqwest::Response,
    context: &str,
) -> Result<T> {
    let bytes = read_bounded_bytes(response, MAX_RESPONSE_BODY_BYTES).await?;
    serde_json::from_slice(&bytes)
        .map_err(|error| Error::io(format!("failed to parse {context}: {error}")))
}

/// Driver for Databricks SQL warehouses using the Statement Execution REST API v2.0.
#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "databricks"
    }

    fn connect(&self, url: &str) -> impl Future<Output = Result<Self::Connection>> + Send {
        ready(Connection::new(url))
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

/// Active Databricks SQL REST connection.
pub struct Connection {
    url: String,
    config: Config,
    client: reqwest::Client,
    poll_timeout: Duration,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

struct StatementCancelGuard {
    chunk_client: ChunkClient,
    statement_id: String,
    active: bool,
}

impl Drop for StatementCancelGuard {
    fn drop(&mut self) {
        if self.active
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let chunk_client = self.chunk_client.clone();
            let statement_id = self.statement_id.clone();
            handle.spawn(async move {
                chunk_client.cancel_statement(statement_id).await;
            });
        }
    }
}

impl Connection {
    /// Creates a new Databricks connection from an rsql `databricks://` URL.
    ///
    /// # Errors
    /// Returns an error if the URL or HTTP client configuration is invalid.
    pub fn new(url: &str) -> Result<Self> {
        let config = Config::from_url(url)?;
        #[cfg(not(any(
            feature = "tls-native-tls",
            feature = "tls-rustls-aws-lc-rs",
            feature = "tls-rustls-ring"
        )))]
        if config.base_url.starts_with("https://") {
            return Err(Error::connection(
                "TLS requested (scheme=https) but rsql_driver_databricks was compiled without a TLS feature; enable tls-native-tls, tls-rustls-aws-lc-rs, or tls-rustls-ring",
            ));
        }
        #[cfg(all(feature = "tls-rustls-ring", not(target_family = "wasm")))]
        install_rustls_ring_provider();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|error| Error::io(format_reqwest_error(error)))?;
        Ok(Self {
            url: url.to_string(),
            config,
            client,
            poll_timeout: DEFAULT_POLL_TIMEOUT,
        })
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.config.base_url
    }

    pub(crate) fn current_catalog(&self) -> Option<&str> {
        self.config.catalog.as_deref()
    }

    pub(crate) fn current_schema(&self) -> Option<&str> {
        self.config.schema.as_deref()
    }

    fn chunk_client(&self) -> ChunkClient {
        ChunkClient {
            client: self.client.clone(),
            base_url: self.config.base_url.clone(),
            token: self.config.token.clone(),
        }
    }

    pub(crate) async fn get_json<T: DeserializeOwned>(
        &self,
        url: &str,
        query: &[(&str, &str)],
    ) -> Result<T> {
        let mut request = self.client.get(url);
        if !query.is_empty() {
            request = request.query(query);
        }
        if let Some(token) = &self.config.token {
            request = request.header(AUTHORIZATION, sensitive_bearer_header(token)?);
        }
        let response = request
            .send()
            .await
            .map_err(|error| Error::io(format_reqwest_error(error)))?;
        let status = response.status();
        if !status.is_success() {
            let body = read_bounded_error_text(response).await;
            return Err(Error::io(format!("Databricks HTTP {status}: {body}")));
        }
        read_bounded_json(response, "Databricks response").await
    }

    async fn run_statement(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<StatementResponse> {
        let url = format!("{}/api/2.0/sql/statements", self.config.base_url);
        let statement_sql = if params.is_empty() {
            sql.to_string()
        } else {
            convert_to_named_placeholders(sql).into_owned()
        };

        let mut body = Map::new();
        body.insert(
            "warehouse_id".to_string(),
            JsonValue::String(self.config.warehouse_id.clone()),
        );
        body.insert("statement".to_string(), JsonValue::String(statement_sql));
        body.insert(
            "wait_timeout".to_string(),
            JsonValue::String(format!("{}s", self.config.wait_timeout_secs)),
        );
        body.insert(
            "on_wait_timeout".to_string(),
            JsonValue::String("CONTINUE".to_string()),
        );
        body.insert(
            "disposition".to_string(),
            JsonValue::String("INLINE".to_string()),
        );
        body.insert(
            "format".to_string(),
            JsonValue::String("JSON_ARRAY".to_string()),
        );
        if let Some(catalog) = &self.config.catalog {
            body.insert("catalog".to_string(), JsonValue::String(catalog.clone()));
        }
        if let Some(schema) = &self.config.schema {
            body.insert("schema".to_string(), JsonValue::String(schema.clone()));
        }
        if !params.is_empty() {
            body.insert(
                "parameters".to_string(),
                JsonValue::Array(to_statement_parameters(params)?),
            );
        }

        let mut request = self.client.post(&url).json(&body);
        if let Some(token) = &self.config.token {
            request = request.header(AUTHORIZATION, sensitive_bearer_header(token)?);
        }
        let response = request
            .send()
            .await
            .map_err(|error| Error::io(format_reqwest_error(error)))?;
        let status = response.status();
        if !status.is_success() {
            let text = read_bounded_error_text(response).await;
            return Err(Error::io(format!("Databricks HTTP {status}: {text}")));
        }
        let mut parsed: StatementResponse =
            read_bounded_json(response, "Databricks response").await?;
        parsed.check_status_error()?;

        if matches!(parsed.status.state.as_str(), "PENDING" | "RUNNING") {
            let Some(statement_id) = parsed.statement_id.clone() else {
                return Err(Error::io(
                    "pending Databricks statement missing statement_id".to_string(),
                ));
            };
            let encoded_id = encode_path_segment(&statement_id);
            let poll_url = format!("{url}/{encoded_id}");
            let mut cancel_guard = StatementCancelGuard {
                chunk_client: self.chunk_client(),
                statement_id: statement_id.clone(),
                active: true,
            };
            let started = Instant::now();
            let mut backoff = INITIAL_POLL_BACKOFF;

            while matches!(parsed.status.state.as_str(), "PENDING" | "RUNNING") {
                let elapsed = started.elapsed();
                if elapsed >= self.poll_timeout {
                    cancel_guard.active = false;
                    self.chunk_client().cancel_statement(statement_id).await;
                    return Err(Error::cancelled("Databricks statement polling timed out"));
                }
                let remaining = self.poll_timeout.saturating_sub(elapsed);
                tokio::time::sleep(backoff.min(remaining)).await;
                backoff = (backoff * 2).min(MAX_POLL_BACKOFF);
                parsed = self.get_json(&poll_url, &[]).await?;
                parsed.check_status_error()?;
            }
            cancel_guard.active = false;
        }

        if parsed.status.state != "SUCCEEDED" {
            return Err(Error::io(format!(
                "Databricks statement ended in unexpected state '{}'",
                parsed.status.state
            )));
        }

        Ok(parsed)
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = DatabricksQueryResult;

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
        let response = self.run_statement(sql, params).await?;
        // Databricks DML statements (INSERT/UPDATE/DELETE/MERGE) return affected-row counts in
        // `data_array` (either single-column or multi-column MERGE summaries with a
        // `num_affected_rows` column).
        if let Some(result) = &response.result
            && result.data_array.len() == 1
            && let Some(first_row) = result.data_array.first()
        {
            let target_col = if first_row.len() == 1 {
                Some(0)
            } else {
                response
                    .manifest
                    .as_ref()
                    .and_then(|m| m.schema.as_ref())
                    .map(|s| s.columns.as_slice())
                    .or_else(|| (!result.columns.is_empty()).then_some(result.columns.as_slice()))
                    .and_then(|cols| {
                        cols.iter()
                            .position(|c| c.name.eq_ignore_ascii_case("num_affected_rows"))
                    })
            };
            if let Some(col_idx) = target_col
                && let Some(cell) = first_row.get(col_idx)
            {
                if let Some(count) = cell.as_u64() {
                    return Ok(count);
                }
                if let Some(text) = cell.as_str()
                    && let Ok(count) = text.parse::<u64>()
                {
                    return Ok(count);
                }
            }
        }
        Ok(response
            .manifest
            .and_then(|m| m.total_row_count)
            .unwrap_or(0))
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let response = self.run_statement(sql, params).await?;
        if response
            .manifest
            .as_ref()
            .and_then(|m| m.truncated)
            .unwrap_or(false)
        {
            return Err(Error::io(
                "Databricks query result was truncated because it exceeded the server's inline result size limit"
                    .to_string(),
            ));
        }
        let total_chunk_count = response.manifest.as_ref().and_then(|m| m.total_chunk_count);

        let columns = response
            .manifest
            .and_then(|m| m.schema)
            .map(|s| s.columns)
            .filter(|cols| !cols.is_empty())
            .or_else(|| response.result.as_ref().map(|r| r.columns.clone()))
            .unwrap_or_default();

        let mut column_infos = Vec::with_capacity(columns.len());
        let mut column_kinds = Vec::with_capacity(columns.len());
        for col in columns {
            let raw_type = col
                .type_text
                .or(col.type_name)
                .unwrap_or_else(|| "STRING".to_string());
            let kind = ColumnKind::from_databricks_type(&raw_type);
            column_infos.push(ColumnInfo::with_type(
                col.name,
                kind.data_type(),
                raw_type,
                None,
            ));
            column_kinds.push(kind);
        }

        let schema = ResultSchema::new(column_infos);
        let (initial_rows, next_chunk_index) = match response.result {
            Some(data) => {
                if data.next_chunk_index == Some(0) {
                    return Err(Error::io(
                        "Databricks query result returned invalid initial next_chunk_index 0"
                            .to_string(),
                    ));
                }
                let next = data
                    .next_chunk_index
                    .or_else(|| total_chunk_count.is_some_and(|t| t > 1).then_some(1));
                (data.data_array, next)
            }
            None => (Vec::new(), None),
        };

        Ok(DatabricksQueryResult::new(
            schema,
            column_kinds,
            self.chunk_client(),
            response.statement_id,
            initial_rows,
            next_chunk_index,
            total_chunk_count,
        ))
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = metadata::get_metadata(self).await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(DatabricksDialect {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{Driver as DynDriver, QueryResultExt, RowExt, TypedConnectionExt};
    use serde_json::json;
    use wiremock::matchers::{body_string_contains, header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn test_driver_trait_methods() -> Result<()> {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "databricks");
        assert_eq!(DynDriver::identifier(&driver), "databricks");
        assert_eq!(format!("{driver:?}"), "Driver");

        let file_type = FileType::from_bytes(b"plain");
        assert!(!TypedDriver::supports_file_type(&driver, file_type));
        assert!(!DynDriver::supports_file_type(&driver, file_type));

        let url = "databricks://127.0.0.1:8000/demo/analytics?warehouse_id=wh1&scheme=http";
        let conn = TypedDriver::connect(&driver, url).await?;
        assert_eq!(conn.url(), url);
        assert!(format!("{conn:?}").contains("Connection"));
        assert!(conn.dialect().is_delimited_identifier_start('`'));

        let dyn_conn = DynDriver::connect(&driver, url).await?;
        assert_eq!(dyn_conn.url(), url);

        assert!(TypedDriver::connect(&driver, "invalid").await.is_err());
        assert!(DynDriver::connect(&driver, "invalid").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_polling_params_and_errors_mock() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        // Execute with async polling PENDING -> SUCCEEDED
        Mock::given(method("POST"))
            .and(path("/api/2.0/sql/statements"))
            .and(header("Authorization", "Bearer dapi_tok"))
            .and(body_string_contains("UPDATE items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statement_id": "stmt_poll",
                "status": {"state": "PENDING"}
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/2.0/sql/statements/stmt_poll"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statement_id": "stmt_poll",
                "status": {"state": "SUCCEEDED"},
                "manifest": {"total_row_count": 1},
                "result": {"data_array": [["4"]]}
            })))
            .mount(&mock)
            .await;

        // Parameterized SELECT verifying ? -> :p1 conversion and named parameters array
        Mock::given(method("POST"))
            .and(path("/api/2.0/sql/statements"))
            .and(body_string_contains(":p1"))
            .and(body_string_contains("\"parameters\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statement_id": "stmt_q",
                "status": {"state": "SUCCEEDED"},
                "manifest": {
                    "schema": {
                        "columns": [
                            {"name": "id", "type_name": "LONG", "type_text": "BIGINT"},
                            {"name": "name"}
                        ]
                    },
                    "total_chunk_count": 1,
                    "total_row_count": 1
                },
                "result": {
                    "data_array": [["7", "Alice"]]
                }
            })))
            .mount(&mock)
            .await;

        // Statement FAILED state
        Mock::given(method("POST"))
            .and(path("/api/2.0/sql/statements"))
            .and(body_string_contains("FAIL_STMT"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statement_id": "stmt_fail",
                "status": {
                    "state": "FAILED",
                    "error": {"error_code": "BAD_REQUEST", "message": "parse error"}
                }
            })))
            .mount(&mock)
            .await;

        // HTTP 500 error
        Mock::given(method("POST"))
            .and(path("/api/2.0/sql/statements"))
            .and(body_string_contains("HTTP_ERR"))
            .respond_with(ResponseTemplate::new(500).set_body_string("server error"))
            .mount(&mock)
            .await;

        let url = format!(
            "databricks://:dapi_tok@{}:{}/demo/analytics?warehouse_id=wh1&scheme=http",
            addr.ip(),
            addr.port()
        );
        let mut conn = Connection::new(&url)?;
        assert_eq!(conn.execute("UPDATE items SET active = true", ()).await?, 4);

        let mut qr = conn
            .query("SELECT id, name FROM items WHERE id = ?", (7i64,))
            .await?;
        let row = qr.next().await?.expect("expected row");
        assert_eq!(row.get::<i64>(0)?, 7);
        assert_eq!(row.get::<&str>(1)?, "Alice");
        assert!(qr.next().await?.is_none());
        drop(qr);

        assert!(conn.query("FAIL_STMT", ()).await.is_err());
        assert!(conn.execute("HTTP_ERR", ()).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_metadata_unity_catalog_paging_mock() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        Mock::given(method("GET"))
            .and(path("/api/2.1/unity-catalog/catalogs"))
            .and(query_param("page_token", "c2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "catalogs": [{"name": "other"}]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/2.1/unity-catalog/catalogs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "catalogs": [{"name": "demo"}],
                "next_page_token": "c2"
            })))
            .mount(&mock)
            .await;

        Mock::given(method("GET"))
            .and(path("/api/2.1/unity-catalog/schemas"))
            .and(query_param("catalog_name", "demo"))
            .and(query_param("page_token", "s2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "schemas": [{"name": "staging"}]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/2.1/unity-catalog/schemas"))
            .and(query_param("catalog_name", "demo"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "schemas": [{"name": "analytics"}],
                "next_page_token": "s2"
            })))
            .mount(&mock)
            .await;

        Mock::given(method("GET"))
            .and(path("/api/2.1/unity-catalog/tables"))
            .and(query_param("catalog_name", "demo"))
            .and(query_param("schema_name", "analytics"))
            .and(query_param("page_token", "t2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tables": [{
                    "name": "active_users",
                    "table_type": "VIEW",
                    "columns": [{"name": "id", "type_text": "bigint", "nullable": true}]
                }]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/2.1/unity-catalog/tables"))
            .and(query_param("catalog_name", "demo"))
            .and(query_param("schema_name", "analytics"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tables": [{
                    "name": "users",
                    "table_type": "MANAGED",
                    "columns": [
                        {"name": "id", "type_text": "bigint", "nullable": false},
                        {"name": "name", "nullable": true}
                    ]
                }],
                "next_page_token": "t2"
            })))
            .mount(&mock)
            .await;

        let url = format!(
            "databricks://{}:{}/demo/analytics?warehouse_id=wh1&scheme=http",
            addr.ip(),
            addr.port()
        );
        let mut conn = Connection::new(&url)?;
        let metadata = conn.metadata().await?;
        let catalog = metadata.current_catalog().expect("missing catalog");
        assert_eq!(catalog.name(), "demo");
        let schema = catalog.current_schema().expect("missing schema");
        assert_eq!(schema.name(), "analytics");
        let users = schema.get("users").expect("missing users table");
        assert!(users.get_column("id").expect("id").not_null());
        assert_eq!(users.columns().count(), 2);
        let view = schema.get_view("active_users").expect("missing view");
        assert_eq!(view.columns().count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_affected_rows_and_error_paths() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        Mock::given(method("POST"))
            .and(path("/api/2.0/sql/statements"))
            .and(body_string_contains("DML_INT"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statement_id": "s1",
                "status": {"state": "SUCCEEDED"},
                "result": {"data_array": [[3]]}
            })))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/2.0/sql/statements"))
            .and(body_string_contains("DML_STR"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statement_id": "s2",
                "status": {"state": "SUCCEEDED"},
                "result": {"data_array": [["7"]]}
            })))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/2.0/sql/statements"))
            .and(body_string_contains("PENDING_NO_ID"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "status": {"state": "PENDING"}
            })))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/2.0/sql/statements"))
            .and(body_string_contains("BAD_JSON"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{invalid"))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/2.0/sql/statements"))
            .and(body_string_contains("NO_RESULT"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statement_id": "s3",
                "status": {"state": "SUCCEEDED"}
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/err500"))
            .respond_with(ResponseTemplate::new(500).set_body_string("server error"))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/bad_json"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{invalid"))
            .mount(&mock)
            .await;

        let url = format!(
            "databricks://:tok@{}:{}/demo/analytics?warehouse_id=wh1&scheme=http",
            addr.ip(),
            addr.port()
        );
        let mut conn = Connection::new(&url)?;
        assert_eq!(conn.execute("DML_INT", ()).await?, 3);
        assert_eq!(conn.execute("DML_STR", ()).await?, 7);
        assert_eq!(conn.execute("NO_RESULT", ()).await?, 0);
        assert!(conn.execute("PENDING_NO_ID", ()).await.is_err());
        assert!(conn.execute("BAD_JSON", ()).await.is_err());

        let mut empty = conn.query("NO_RESULT", ()).await?;
        assert!(empty.next().await?.is_none());
        drop(empty);

        let err500: Result<serde_json::Value> =
            conn.get_json(&format!("{}/err500", mock.uri()), &[]).await;
        assert!(err500.is_err());
        let bad_json: Result<serde_json::Value> = conn
            .get_json(&format!("{}/bad_json", mock.uri()), &[])
            .await;
        assert!(bad_json.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn unqualified_statement_uses_manifest_when_cell_is_not_a_count() -> Result<()> {
        let mock = MockServer::start().await;
        Mock::given(method("POST")).respond_with(ResponseTemplate::new(200)
            .set_body_json(json!({"status":{"state":"SUCCEEDED"}, "manifest":{"total_row_count":7}, "result":{"data_array":[["n/a"]]}}))).mount(&mock).await;
        let mut conn = Connection::new(&format!(
            "databricks://{}?warehouse_id=wh1&scheme=http",
            mock.address()
        ))?;
        assert_eq!(conn.execute_refs("UPDATE example", &[]).await?, 7);
        Ok(())
    }
}
