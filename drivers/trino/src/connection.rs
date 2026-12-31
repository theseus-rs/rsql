use crate::config::Config;
use crate::convert::{ColumnKind, format_sql_literal};
use crate::metadata;
use crate::results::{
    DEFAULT_POLL_TIMEOUT, INITIAL_POLL_BACKOFF, MAX_POLL_BACKOFF, PageClient, StatementResponse,
    TrinoQueryResult,
};
use file_type::FileType;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use rsql_driver::{
    ColumnInfo, Error, Metadata, Result, ResultSchema, TypedConnection, TypedDriver, ValueRef,
    redact_url,
};
use sqlparser::dialect::{AnsiDialect, Dialect};
use std::collections::BTreeMap;
use std::fmt;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use url::Url;

const PREPARED_STATEMENT_NAME: &str = "rsql_stmt";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

const SESSION_VALUE_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

#[derive(Debug, Default)]
pub(crate) struct SessionState {
    pub(crate) catalog: Option<String>,
    pub(crate) schema: Option<String>,
    pub(crate) session_properties: BTreeMap<String, String>,
}

impl SessionState {
    pub(crate) fn apply_headers(&mut self, headers: &HeaderMap) {
        if let Some(catalog) = headers
            .get("X-Trino-Set-Catalog")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
        {
            self.catalog = Some(catalog.to_string());
        }
        if let Some(schema) = headers
            .get("X-Trino-Set-Schema")
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
        {
            self.schema = Some(schema.to_string());
        }
        for value in headers.get_all("X-Trino-Set-Session") {
            if let Ok(raw) = value.to_str() {
                for entry in raw.split(',') {
                    let entry = entry.trim();
                    if let Some((key, val)) = entry.split_once('=') {
                        let key = key.trim();
                        if key.is_empty() {
                            continue;
                        }
                        let decoded_val = percent_decode_str(val.trim())
                            .decode_utf8_lossy()
                            .into_owned();
                        self.session_properties.insert(key.to_string(), decoded_val);
                    }
                }
            }
        }
        for value in headers.get_all("X-Trino-Clear-Session") {
            if let Ok(raw) = value.to_str() {
                for key in raw.split(',') {
                    let key = key.trim();
                    if !key.is_empty() {
                        self.session_properties.remove(key);
                    }
                }
            }
        }
    }

    fn encode_session_header(&self) -> Option<String> {
        if self.session_properties.is_empty() {
            return None;
        }
        let joined = self
            .session_properties
            .iter()
            .map(|(k, v)| {
                let encoded = utf8_percent_encode(v, SESSION_VALUE_ENCODE_SET);
                format!("{k}={encoded}")
            })
            .collect::<Vec<_>>()
            .join(",");
        Some(joined)
    }
}

struct QueryCancelGuard {
    page_client: PageClient,
    next_uri: Option<String>,
}

impl Drop for QueryCancelGuard {
    fn drop(&mut self) {
        if let Some(uri) = self.next_uri.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(self.page_client.clone().cancel_query(uri));
        }
    }
}

/// Driver for Trino servers using the Trino HTTP client protocol (`/v1/statement`).
#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "trino"
    }

    fn connect(&self, url: &str) -> impl Future<Output = Result<Self::Connection>> + Send {
        ready(Connection::new(url))
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

/// Active Trino HTTP session.
pub struct Connection {
    url: String,
    config: Config,
    base_origin: url::Origin,
    client: reqwest::Client,
    session: Arc<Mutex<SessionState>>,
    poll_timeout: Duration,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .field("config", &self.config)
            .field("catalog", &state.catalog)
            .field("schema", &state.schema)
            .finish_non_exhaustive()
    }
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
            "Trino HTTP response exceeds maximum allowed size of {max_bytes} bytes"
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
                "Trino HTTP response exceeds maximum allowed size of {max_bytes} bytes"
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

pub(crate) async fn read_bounded_json<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T> {
    let bytes = read_bounded_bytes(response, MAX_RESPONSE_BODY_BYTES).await?;
    serde_json::from_slice(&bytes)
        .map_err(|error| Error::io(format!("failed to parse Trino response: {error}")))
}

pub(crate) fn format_reqwest_error(error: reqwest::Error) -> String {
    let redacted_url = error.url().map(|url| redact_url(url.as_str()));
    let base = error.without_url();
    match redacted_url {
        Some(url) => format!("{base} for url ({url})"),
        None => base.to_string(),
    }
}

impl Connection {
    /// Creates a new Trino connection from an rsql `trino://` URL.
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
                "TLS requested (scheme=https) but rsql_driver_trino was compiled without a TLS feature; enable tls-native-tls, tls-rustls-aws-lc-rs, or tls-rustls-ring",
            ));
        }
        #[cfg(all(feature = "tls-rustls-ring", not(target_family = "wasm")))]
        install_rustls_ring_provider();
        let base_origin = Url::parse(&config.base_url)
            .map_err(|error| Error::invalid_url(error.to_string()))?
            .origin();
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|error| Error::io(format_reqwest_error(error)))?;
        let catalog = config.catalog.clone();
        let schema = config.schema.clone();
        Ok(Self {
            url: url.to_string(),
            config,
            base_origin,
            client,
            session: Arc::new(Mutex::new(SessionState {
                catalog,
                schema,
                session_properties: BTreeMap::new(),
            })),
            poll_timeout: DEFAULT_POLL_TIMEOUT,
        })
    }

    pub(crate) fn current_catalog(&self) -> Option<String> {
        self.session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .catalog
            .clone()
    }

    pub(crate) fn current_schema(&self) -> Option<String> {
        self.session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .schema
            .clone()
    }

    fn page_client(&self) -> PageClient {
        PageClient {
            client: self.client.clone(),
            base_origin: self.base_origin.clone(),
            user: self.config.user.clone(),
            auth: self.config.auth.clone(),
            session: Some(Arc::clone(&self.session)),
        }
    }

    async fn submit_statement(
        &self,
        sql: &str,
        params: &[ValueRef<'_>],
    ) -> Result<StatementResponse> {
        let statement_url = format!("{}/v1/statement", self.config.base_url);
        let mut request = self
            .client
            .post(&statement_url)
            .header("X-Trino-User", &self.config.user)
            .header("X-Trino-Source", &self.config.source);

        let (catalog, schema, session_header) = {
            let state = self
                .session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                state.catalog.clone(),
                state.schema.clone(),
                state.encode_session_header(),
            )
        };
        if let Some(catalog) = catalog {
            request = request.header("X-Trino-Catalog", catalog);
        }
        if let Some(schema) = schema {
            request = request.header("X-Trino-Schema", schema);
        }
        if let Some(time_zone) = &self.config.time_zone {
            request = request.header("X-Trino-Time-Zone", time_zone);
        }
        if let Some(joined) = session_header {
            request = request.header("X-Trino-Session", joined);
        }
        if let Some(auth_header) = self.config.auth.header_value() {
            let mut val = HeaderValue::from_str(&auth_header)
                .map_err(|error| Error::conversion(error.to_string()))?;
            val.set_sensitive(true);
            request = request.header(AUTHORIZATION, val);
        }

        let body = if params.is_empty() {
            sql.to_string()
        } else {
            let encoded_sql = utf8_percent_encode(sql, NON_ALPHANUMERIC).to_string();
            request = request.header(
                "X-Trino-Prepared-Statement",
                format!("{PREPARED_STATEMENT_NAME}={encoded_sql}"),
            );
            let args: Vec<String> = params
                .iter()
                .map(format_sql_literal)
                .collect::<Result<_>>()?;
            format!(
                "EXECUTE {PREPARED_STATEMENT_NAME} USING {}",
                args.join(", ")
            )
        };

        let response = request
            .body(body)
            .send()
            .await
            .map_err(|error| Error::io(format_reqwest_error(error)))?;
        let status = response.status();
        let headers = response.headers().clone();
        if !status.is_success() {
            let text = read_bounded_error_text(response).await;
            return Err(Error::io(format!("Trino HTTP {status}: {text}")));
        }
        self.apply_response_headers(&headers);
        let parsed: StatementResponse = read_bounded_json(response).await?;
        parsed.check_error()?;
        Ok(parsed)
    }

    fn apply_response_headers(&self, headers: &HeaderMap) {
        self.session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .apply_headers(headers);
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = TrinoQueryResult;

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
        let mut response = self.submit_statement(sql, params).await?;
        let mut update_count = response.update_count;
        let started = Instant::now();
        let mut backoff = INITIAL_POLL_BACKOFF;
        let mut pages_fetched = 0usize;
        let mut seen_uris = std::collections::HashSet::new();
        let mut cancel_guard = QueryCancelGuard {
            page_client: self.page_client(),
            next_uri: None,
        };

        while let Some(next_uri) = response.next_uri {
            cancel_guard.next_uri = Some(next_uri.clone());
            if seen_uris.contains(&next_uri) {
                cancel_guard.next_uri = None;
                self.page_client().cancel_query(next_uri).await;
                return Err(Error::io(
                    "Trino statement polling encountered duplicate nextUri cycle".to_string(),
                ));
            }
            pages_fetched = pages_fetched.saturating_add(1);
            if pages_fetched > crate::results::MAX_RESULT_PAGES {
                cancel_guard.next_uri = None;
                self.page_client().cancel_query(next_uri).await;
                return Err(Error::io(format!(
                    "Trino statement polling exceeded maximum page count ({})",
                    crate::results::MAX_RESULT_PAGES
                )));
            }
            let elapsed = started.elapsed();
            if elapsed >= self.poll_timeout {
                cancel_guard.next_uri = None;
                self.page_client().cancel_query(next_uri).await;
                return Err(Error::cancelled("Trino statement polling timed out"));
            }
            if pages_fetched > 1 {
                let remaining = self.poll_timeout.saturating_sub(elapsed);
                tokio::time::sleep(backoff.min(remaining)).await;
                backoff = (backoff * 2).min(MAX_POLL_BACKOFF);
            }
            let fetched_uri = next_uri.clone();
            let (next_response, _headers) = self.page_client().fetch_page(next_uri).await?;
            cancel_guard.next_uri = next_response.next_uri.clone();
            if next_response.update_count.is_some() {
                seen_uris.insert(fetched_uri);
                update_count = next_response.update_count;
                backoff = INITIAL_POLL_BACKOFF;
            }
            response = next_response;
        }
        cancel_guard.next_uri = None;

        Ok(update_count.unwrap_or(0))
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let mut response = self.submit_statement(sql, params).await?;
        let started = Instant::now();
        let mut backoff = INITIAL_POLL_BACKOFF;
        let mut polls = 0usize;
        let mut cancel_guard = QueryCancelGuard {
            page_client: self.page_client(),
            next_uri: response.next_uri.clone(),
        };

        while response.columns.is_none() {
            let Some(next_uri) = response.next_uri else {
                break;
            };
            cancel_guard.next_uri = Some(next_uri.clone());
            if polls >= crate::results::MAX_RESULT_PAGES {
                cancel_guard.next_uri = None;
                self.page_client().cancel_query(next_uri).await;
                return Err(Error::io(format!(
                    "Trino query polling exceeded maximum page count ({})",
                    crate::results::MAX_RESULT_PAGES
                )));
            }
            let elapsed = started.elapsed();
            if elapsed >= self.poll_timeout {
                cancel_guard.next_uri = None;
                self.page_client().cancel_query(next_uri).await;
                return Err(Error::cancelled("Trino query polling timed out"));
            }
            if polls > 0 {
                let remaining = self.poll_timeout.saturating_sub(elapsed);
                tokio::time::sleep(backoff.min(remaining)).await;
                backoff = (backoff * 2).min(MAX_POLL_BACKOFF);
            }
            polls += 1;
            let (next_response, _headers) = self.page_client().fetch_page(next_uri).await?;
            cancel_guard.next_uri = next_response.next_uri.clone();
            response = next_response;
        }
        // Ownership of any remaining next_uri transfers to TrinoQueryResult's Drop guard.
        cancel_guard.next_uri = None;

        let columns = response.columns.unwrap_or_default();
        let mut column_infos = Vec::with_capacity(columns.len());
        let mut column_kinds = Vec::with_capacity(columns.len());
        for col in columns {
            let kind = ColumnKind::from_trino_type(&col.raw_type);
            column_infos.push(ColumnInfo::with_type(
                col.name,
                kind.data_type(),
                col.raw_type,
                None,
            ));
            column_kinds.push(kind);
        }

        let schema = ResultSchema::new(column_infos);
        let initial_rows = response.data.unwrap_or_default();
        Ok(TrinoQueryResult::new(
            schema,
            column_kinds,
            self.page_client(),
            initial_rows,
            response.next_uri,
            self.poll_timeout,
        ))
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = metadata::get_metadata(self).await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(AnsiDialect {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{
        Driver as DynDriver, QueryResult, QueryResultExt, RowExt, TypedConnectionExt,
    };
    use serde_json::json;
    use wiremock::matchers::{body_string_contains, header, header_exists, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn test_driver_trait_methods() -> Result<()> {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "trino");
        assert_eq!(DynDriver::identifier(&driver), "trino");
        assert_eq!(format!("{driver:?}"), "Driver");

        let file_type = FileType::from_bytes(b"plain");
        assert!(!TypedDriver::supports_file_type(&driver, file_type));
        assert!(!DynDriver::supports_file_type(&driver, file_type));

        let url = "trino://admin@localhost:8080/memory/default?scheme=http";
        let conn = TypedDriver::connect(&driver, url).await?;
        assert_eq!(conn.url(), url);
        assert!(format!("{conn:?}").contains("Connection"));
        assert!(conn.dialect().is_delimited_identifier_start('"'));

        let dyn_conn = DynDriver::connect(&driver, url).await?;
        assert_eq!(dyn_conn.url(), url);

        assert!(TypedDriver::connect(&driver, "invalid").await.is_err());
        assert!(DynDriver::connect(&driver, "invalid").await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_query_params_headers_and_errors_mock() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();
        let uri = mock.uri();

        // Execute with USE catalog/schema + session headers + updateCount on final page
        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(header("X-Trino-User", "alice"))
            .and(header("Authorization", "Bearer mytok"))
            .and(header("X-Trino-Time-Zone", "UTC"))
            .and(body_string_contains("INSERT INTO items"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("X-Trino-Set-Catalog", "iceberg")
                    .insert_header("X-Trino-Set-Schema", "analytics")
                    .insert_header("X-Trino-Set-Session", "query_max_run_time=5m")
                    .set_body_json(json!({
                        "nextUri": format!("{uri}/v1/statement/exec/1")
                    })),
            )
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/statement/exec/1"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("X-Trino-Clear-Session", "query_max_run_time")
                    .set_body_json(json!({
                        "updateCount": 3
                    })),
            )
            .mount(&mock)
            .await;

        // Parameterized SELECT uses X-Trino-Prepared-Statement + EXECUTE rsql_stmt USING ...
        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(header_exists("X-Trino-Prepared-Statement"))
            .and(header("X-Trino-Catalog", "iceberg"))
            .and(header("X-Trino-Schema", "analytics"))
            .and(body_string_contains("EXECUTE rsql_stmt USING 42, 'Alice'"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "nextUri": format!("{uri}/v1/statement/q/1")
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/statement/q/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "columns": [
                    {"name": "id", "type": "integer"},
                    {"name": "name", "type": "varchar"}
                ],
                "data": [[42, "Alice"]]
            })))
            .mount(&mock)
            .await;

        // Query error response from Trino
        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(body_string_contains("BAD SQL"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "error": {
                    "message": "syntax error",
                    "errorName": "SYNTAX_ERROR"
                }
            })))
            .mount(&mock)
            .await;

        // HTTP 500 error
        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(body_string_contains("HTTP_ERR"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&mock)
            .await;

        let url = format!(
            "trino://alice@{}:{}/memory/default?scheme=http&access_token=mytok&time_zone=UTC",
            addr.ip(),
            addr.port()
        );
        let mut conn = Connection::new(&url)?;
        assert_eq!(conn.execute("INSERT INTO items VALUES (1)", ()).await?, 3);
        assert_eq!(conn.current_catalog().as_deref(), Some("iceberg"));
        assert_eq!(conn.current_schema().as_deref(), Some("analytics"));
        assert!(
            conn.session
                .lock()
                .expect("session lock")
                .session_properties
                .is_empty()
        );

        let mut qr = conn
            .query(
                "SELECT id, name FROM items WHERE id = ? AND name = ?",
                (42i32, "Alice"),
            )
            .await?;
        let row = qr.next().await?.expect("expected row");
        assert_eq!(row.get::<i32>(0)?, 42);
        assert_eq!(row.get::<&str>(1)?, "Alice");
        assert!(qr.next().await?.is_none());
        drop(qr);

        assert!(conn.query("BAD SQL", ()).await.is_err());
        assert!(conn.execute("HTTP_ERR", ()).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_metadata_mock() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(body_string_contains("SHOW CATALOGS"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "columns": [{"name": "Catalog", "type": "varchar"}],
                "data": [["memory"], ["system"], [null]]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(body_string_contains("information_schema.schemata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "columns": [{"name": "schema_name", "type": "varchar"}],
                "data": [["default"],[null]]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(body_string_contains("information_schema.tables"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "columns": [
                    {"name": "table_schema", "type": "varchar"},
                    {"name": "table_name", "type": "varchar"},
                    {"name": "table_type", "type": "varchar"}
                ],
                "data": [
                    ["default", "users", "BASE TABLE"],
                    ["default", "active_users", "VIEW"],
                    ["missing","other","BASE TABLE"],
                    [null,"users","VIEW"]
                ]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(body_string_contains("information_schema.columns"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "columns": [
                    {"name": "table_schema", "type": "varchar"},
                    {"name": "table_name", "type": "varchar"},
                    {"name": "column_name", "type": "varchar"},
                    {"name": "data_type", "type": "varchar"},
                    {"name": "is_nullable", "type": "varchar"},
                    {"name": "column_default", "type": "varchar"}
                ],
                "data": [
                    ["default", "users", "id", "bigint", "NO", null],
                    ["default", "users", "name", "varchar", "YES", "'anon'"],
                    ["default", "active_users", "id", "bigint", "YES", null],
                    ["default", "absent", "id", "bigint", "YES", null],
                    ["missing", "absent", "id", "bigint", "YES", null],
                    [null, "users", "id", "bigint", "YES", null]
                ]
            })))
            .mount(&mock)
            .await;

        let url = format!(
            "trino://test@{}:{}/memory/default?scheme=http",
            addr.ip(),
            addr.port()
        );
        let mut conn = Connection::new(&url)?;
        let metadata = conn.metadata().await?;
        let catalog = metadata.current_catalog().expect("missing catalog");
        assert_eq!(catalog.name(), "memory");
        let schema = catalog.current_schema().expect("missing schema");
        assert_eq!(schema.name(), "default");
        let users = schema.get("users").expect("missing users table");
        assert_eq!(users.columns().count(), 2);
        let id_col = users.get_column("id").expect("missing id column");
        assert!(id_col.not_null());
        let name_col = users.get_column("name").expect("missing name column");
        assert_eq!(name_col.default(), Some("'anon'"));
        let view = schema.get_view("active_users").expect("missing view");
        assert_eq!(view.columns().count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_session_headers_timezone_paging_and_errors() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();
        let uri = mock.uri();

        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(header("X-Trino-Time-Zone", "UTC"))
            .and(body_string_contains("SET SESSION"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("X-Trino-Set-Catalog", "hive")
                    .insert_header("X-Trino-Set-Schema", "analytics")
                    .insert_header("X-Trino-Set-Session", "query_max_run_time=5m")
                    .set_body_json(json!({
                        "nextUri": format!("{uri}/exec/page2")
                    })),
            )
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/exec/page2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "updateCount": 4
            })))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(header("X-Trino-Session", "query_max_run_time=5m"))
            .and(body_string_contains("RESET SESSION"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("X-Trino-Clear-Session", "query_max_run_time")
                    .set_body_json(json!({})),
            )
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(body_string_contains("BAD JSON"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{invalid"))
            .mount(&mock)
            .await;

        let url = format!(
            "trino://test@{}:{}/memory/default?scheme=http&time_zone=UTC",
            addr.ip(),
            addr.port()
        );
        let mut conn = Connection::new(&url)?;
        let count = conn
            .execute("SET SESSION query_max_run_time = '5m'", ())
            .await?;
        assert_eq!(count, 4);
        assert_eq!(conn.current_catalog().as_deref(), Some("hive"));
        assert_eq!(conn.current_schema().as_deref(), Some("analytics"));

        // Second query sends X-Trino-Session and receives empty columns with no nextUri
        let mut empty = conn.query("RESET SESSION query_max_run_time", ()).await?;
        assert!(empty.schema().is_empty());
        assert!(empty.next().await?.is_none());
        drop(empty);

        // Invalid JSON response body errors cleanly
        assert!(conn.execute("BAD JSON", ()).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn statement_without_defaults_ignores_malformed_session_headers() -> Result<()> {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("X-Trino-Set-Session", "invalid")
                    .set_body_json(json!({"updateCount": 2})),
            )
            .mount(&mock)
            .await;
        let mut conn = Connection::new(&format!("trino://alice@{}?scheme=http", mock.address()))?;
        let mut headers = HeaderMap::new();
        headers.insert(
            "X-Trino-Clear-Session",
            HeaderValue::from_bytes(&[0xff]).unwrap(),
        );
        conn.apply_response_headers(&headers);
        assert_eq!(conn.execute_refs("DELETE FROM example", &[]).await?, 2);
        assert!(
            conn.session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .session_properties
                .is_empty()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_next_uri_ssrf_rejection_timeout_and_debug_redaction() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();
        let uri = mock.uri();

        // Cross-origin nextUri must be rejected before sending Authorization
        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(body_string_contains("SSRF_HOST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "nextUri": "http://169.254.169.254/latest/meta-data/"
            })))
            .mount(&mock)
            .await;

        // Infinite empty poll triggers bounded timeout and sends DELETE cancellation
        Mock::given(method("POST"))
            .and(path("/v1/statement"))
            .and(body_string_contains("SPIN_FOREVER"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "nextUri": format!("{uri}/v1/statement/spin")
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/statement/spin"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "nextUri": format!("{uri}/v1/statement/spin")
            })))
            .mount(&mock)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/v1/statement/spin"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&mock)
            .await;

        let url = format!(
            "trino://alice:supersecret@{}:{}/memory/default?scheme=http",
            addr.ip(),
            addr.port()
        );
        let mut conn = Connection::new(&url)?;
        let debug_str = format!("{conn:?}");
        assert!(!debug_str.contains("supersecret"));

        // SSRF rejected
        let err = conn
            .execute("SSRF_HOST", ())
            .await
            .expect_err("cross-origin nextUri must fail");
        assert!(err.to_string().contains("origin"));

        // Bounded polling timeout returns Cancelled instead of spinning forever
        conn.poll_timeout = Duration::from_millis(120);
        let err = conn
            .execute("SPIN_FOREVER", ())
            .await
            .expect_err("infinite poll must time out");
        assert!(matches!(err.kind(), rsql_driver::ErrorKind::Cancelled(_)));
        Ok(())
    }
}
