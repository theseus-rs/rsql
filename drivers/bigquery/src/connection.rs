use crate::config::Config;
use crate::convert::{ColumnSpec, to_query_parameters};
use crate::metadata;
use crate::results::{BigQueryQueryResult, PageClient, QueryResponse};
use file_type::FileType;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use rsql_driver::{
    ColumnInfo, Error, Metadata, Result, ResultSchema, TypedConnection, TypedDriver, ValueRef,
    redact_url,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value as JsonValue, json};
use sqlparser::dialect::{BigQueryDialect, Dialect};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const INITIAL_POLL_BACKOFF: Duration = Duration::from_millis(200);
const MAX_POLL_BACKOFF: Duration = Duration::from_secs(2);
const DEFAULT_POLL_TIMEOUT: Duration = Duration::from_secs(300);

/// RFC 3986 path-segment encoding set (preserves unreserved characters `-._~` and encodes `/`, `?`,
/// `#`, `%`, `@`, etc.).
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

pub(crate) fn sensitive_auth_header(header: &str) -> Result<HeaderValue> {
    let mut val =
        HeaderValue::from_str(header).map_err(|error| Error::conversion(error.to_string()))?;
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
            "BigQuery HTTP response exceeds maximum allowed size of {max_bytes} bytes"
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
                "BigQuery HTTP response exceeds maximum allowed size of {max_bytes} bytes"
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

/// Driver for Google `BigQuery` using the `BigQuery` REST API v2.
#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "bigquery"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        Connection::new(url).await
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

/// Active Google `BigQuery` REST connection.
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

struct JobCancelGuard {
    page_client: PageClient,
    job_id: String,
    active: bool,
}

impl Drop for JobCancelGuard {
    fn drop(&mut self) {
        if self.active
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let page_client = self.page_client.clone();
            let job_id = self.job_id.clone();
            handle.spawn(async move {
                page_client.cancel_job(job_id).await;
            });
        }
    }
}

impl Connection {
    /// Creates a new `BigQuery` connection from an rsql `bigquery://` URL.
    ///
    /// # Errors
    /// Returns an error if the URL, credentials file, or HTTP client configuration is invalid.
    pub async fn new(url: &str) -> Result<Self> {
        let config = Config::from_url(url).await?;
        #[cfg(not(any(
            feature = "tls-native-tls",
            feature = "tls-rustls-aws-lc-rs",
            feature = "tls-rustls-ring"
        )))]
        if config.base_url.starts_with("https://") || config.auth.uses_https_token_uri() {
            return Err(Error::connection(
                "TLS requested (scheme=https) but rsql_driver_bigquery was compiled without a TLS feature; enable tls-native-tls, tls-rustls-aws-lc-rs, or tls-rustls-ring",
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

    pub(crate) fn project(&self) -> &str {
        &self.config.project
    }

    pub(crate) fn default_dataset(&self) -> Option<&str> {
        self.config.dataset.as_deref()
    }

    fn page_client(&self, location_override: Option<String>) -> PageClient {
        PageClient {
            client: self.client.clone(),
            base_url: self.config.base_url.clone(),
            project: self.config.project.clone(),
            location: location_override.or_else(|| self.config.location.clone()),
            auth: self.config.auth.clone(),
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
        if let Some(header) = self.config.auth.authorization_header(&self.client).await? {
            request = request.header(AUTHORIZATION, sensitive_auth_header(&header)?);
        }
        let response = request
            .send()
            .await
            .map_err(|error| Error::io(format_reqwest_error(error)))?;
        let status = response.status();
        if !status.is_success() {
            let body = read_bounded_error_text(response).await;
            return Err(Error::io(format!("BigQuery HTTP {status}: {body}")));
        }
        read_bounded_json(response, "BigQuery response").await
    }

    async fn run_query(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<QueryResponse> {
        let encoded_project = encode_path_segment(&self.config.project);
        let url = format!(
            "{}/bigquery/v2/projects/{encoded_project}/queries",
            self.config.base_url
        );
        let mut body = Map::new();
        body.insert("query".to_string(), JsonValue::String(sql.to_string()));
        body.insert("useLegacySql".to_string(), JsonValue::Bool(false));
        body.insert(
            "timeoutMs".to_string(),
            JsonValue::Number(self.config.timeout_ms.into()),
        );
        if let Some(dataset) = &self.config.dataset {
            body.insert(
                "defaultDataset".to_string(),
                json!({
                    "projectId": self.config.project,
                    "datasetId": dataset
                }),
            );
        }
        if let Some(location) = &self.config.location {
            body.insert("location".to_string(), JsonValue::String(location.clone()));
        }
        if !params.is_empty() {
            body.insert(
                "parameterMode".to_string(),
                JsonValue::String("POSITIONAL".to_string()),
            );
            body.insert(
                "queryParameters".to_string(),
                JsonValue::Array(to_query_parameters(params)),
            );
        }

        let mut request = self.client.post(&url).json(&body);
        if let Some(header) = self.config.auth.authorization_header(&self.client).await? {
            request = request.header(AUTHORIZATION, sensitive_auth_header(&header)?);
        }
        let response = request
            .send()
            .await
            .map_err(|error| Error::io(format_reqwest_error(error)))?;
        let status = response.status();
        if !status.is_success() {
            let text = read_bounded_error_text(response).await;
            return Err(Error::io(format!("BigQuery HTTP {status}: {text}")));
        }
        let mut parsed: QueryResponse = read_bounded_json(response, "BigQuery response").await?;
        parsed.check_errors()?;

        if !parsed.job_complete {
            let Some(initial_job_ref) = parsed.job_reference.clone() else {
                return Err(Error::io(
                    "incomplete BigQuery job response missing jobReference".to_string(),
                ));
            };
            let job_id = initial_job_ref.job_id.clone();
            let job_location = initial_job_ref.location.clone();
            let poll_client = self.page_client(job_location);
            let mut cancel_guard = JobCancelGuard {
                page_client: poll_client.clone(),
                job_id: job_id.clone(),
                active: true,
            };
            let started = Instant::now();
            let mut backoff = INITIAL_POLL_BACKOFF;

            while !parsed.job_complete {
                let elapsed = started.elapsed();
                if elapsed >= self.poll_timeout {
                    cancel_guard.active = false;
                    poll_client.clone().cancel_job(job_id).await;
                    return Err(Error::cancelled("BigQuery job polling timed out"));
                }
                let remaining = self.poll_timeout.saturating_sub(elapsed);
                tokio::time::sleep(backoff.min(remaining)).await;
                backoff = (backoff * 2).min(MAX_POLL_BACKOFF);
                parsed = poll_client
                    .clone()
                    .get_query_results(job_id.clone(), None)
                    .await?;
            }
            cancel_guard.active = false;
            match parsed.job_reference.as_mut() {
                None => parsed.job_reference = Some(initial_job_ref),
                Some(final_ref) => {
                    if final_ref.job_id.is_empty() {
                        final_ref.job_id = initial_job_ref.job_id;
                    }
                    if final_ref.location.is_none() {
                        final_ref.location = initial_job_ref.location;
                    }
                }
            }
        }

        Ok(parsed)
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = BigQueryQueryResult;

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
        let response = self.run_query(sql, params).await?;
        let affected = response
            .num_dml_affected_rows
            .as_deref()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        Ok(affected)
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let response = self.run_query(sql, params).await?;
        let fields = response.schema.map_or_else(Vec::new, |s| s.fields);
        let mut specs = Vec::with_capacity(fields.len());
        let mut column_infos = Vec::with_capacity(fields.len());
        for field in &fields {
            let spec = ColumnSpec::from_field(field);
            column_infos.push(ColumnInfo::with_type(
                spec.name.clone(),
                spec.data_type(),
                spec.native_type.clone(),
                spec.nullable,
            ));
            specs.push(spec);
        }
        let schema = ResultSchema::new(column_infos);
        let (job_id, job_location) = match response.job_reference {
            Some(job_ref) => (Some(job_ref.job_id), job_ref.location),
            None => (None, None),
        };
        Ok(BigQueryQueryResult::new(
            schema,
            specs,
            self.page_client(job_location),
            job_id,
            response.rows,
            response.page_token,
        ))
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = metadata::get_metadata(self).await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(BigQueryDialect {})
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{Driver as DynDriver, QueryResultExt, RowExt, TypedConnectionExt};
    use wiremock::matchers::{body_string_contains, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn test_driver_trait_methods() -> Result<()> {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "bigquery");
        assert_eq!(DynDriver::identifier(&driver), "bigquery");
        assert_eq!(format!("{driver:?}"), "Driver");

        let file_type = FileType::from_bytes(b"plain");
        assert!(!TypedDriver::supports_file_type(&driver, file_type));
        assert!(!DynDriver::supports_file_type(&driver, file_type));

        let url = "bigquery://127.0.0.1:9050/test-project/test_dataset?scheme=http";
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
    async fn test_execute_polling_query_and_errors_mock() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        // Execute DML returning numDmlAffectedRows after polling an incomplete job
        Mock::given(method("POST"))
            .and(path("/bigquery/v2/projects/proj/queries"))
            .and(header("Authorization", "Bearer tok123"))
            .and(body_string_contains("UPDATE users"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jobReference": {"jobId": "job_poll"},
                "jobComplete": false
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj/queries/job_poll"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jobReference": {"jobId": "job_poll"},
                "jobComplete": true,
                "numDmlAffectedRows": "5"
            })))
            .mount(&mock)
            .await;

        // Parameterized SELECT
        Mock::given(method("POST"))
            .and(path("/bigquery/v2/projects/proj/queries"))
            .and(body_string_contains("POSITIONAL"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jobReference": {"jobId": "job_q"},
                "jobComplete": true,
                "schema": {
                    "fields": [
                        {"name": "id", "type": "INT64", "mode": "REQUIRED"},
                        {"name": "name", "type": "STRING", "mode": "NULLABLE"}
                    ]
                },
                "rows": [{"f": [{"v": "7"}, {"v": "Alice"}]}]
            })))
            .mount(&mock)
            .await;

        // BigQuery error payload in 200 body
        Mock::given(method("POST"))
            .and(path("/bigquery/v2/projects/proj/queries"))
            .and(body_string_contains("ERR_BODY"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jobComplete": true,
                "errors": [{"reason": "invalidQuery", "message": "bad syntax"}]
            })))
            .mount(&mock)
            .await;

        // HTTP 400 error
        Mock::given(method("POST"))
            .and(path("/bigquery/v2/projects/proj/queries"))
            .and(body_string_contains("ERR_HTTP"))
            .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
            .mount(&mock)
            .await;

        let url = format!(
            "bigquery://{}:{}/proj/ds1?scheme=http&access_token=tok123&location=US",
            addr.ip(),
            addr.port()
        );
        let mut conn = Connection::new(&url).await?;
        assert!(!format!("{conn:?}").contains("tok123"));
        assert_eq!(conn.execute("UPDATE users SET active = true", ()).await?, 5);

        let mut qr = conn
            .query("SELECT id, name FROM users WHERE id = ?", (7i64,))
            .await?;
        let row = qr.next().await?.expect("expected row");
        assert_eq!(row.get::<i64>(0)?, 7);
        assert_eq!(row.get::<&str>(1)?, "Alice");
        assert!(qr.next().await?.is_none());
        drop(qr);

        assert!(conn.query("ERR_BODY", ()).await.is_err());
        assert!(conn.execute("ERR_HTTP", ()).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_metadata_mock() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj/datasets"))
            .and(wiremock::matchers::query_param("pageToken", "ds_p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "datasets": [
                    {"datasetReference": {"datasetId": "other_ds"}}
                ]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj/datasets"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "datasets": [
                    {"datasetReference": {"datasetId": "analytics"}}
                ],
                "nextPageToken": "ds_p2"
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj/datasets/analytics/tables"))
            .and(wiremock::matchers::query_param("pageToken", "tbl_p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tables": [
                    {"tableReference": {"tableId": "active_users"}, "type": "VIEW"}
                ]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj/datasets/analytics/tables"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tables": [
                    {"tableReference": {"tableId": "users"}, "type": "TABLE"}
                ],
                "nextPageToken": "tbl_p2"
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/bigquery/v2/projects/proj/datasets/analytics/tables/users",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "type": "TABLE",
                "schema": {
                    "fields": [
                        {"name": "id", "type": "INT64", "mode": "REQUIRED"},
                        {"name": "tags", "type": "STRING", "mode": "REPEATED"}
                    ]
                }
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/bigquery/v2/projects/proj/datasets/analytics/tables/active_users",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "type": "VIEW",
                "schema": {
                    "fields": [
                        {"name": "id", "type": "INT64", "mode": "NULLABLE"}
                    ]
                }
            })))
            .mount(&mock)
            .await;

        let url = format!(
            "bigquery://{}:{}/proj/analytics?scheme=http",
            addr.ip(),
            addr.port()
        );
        let mut conn = Connection::new(&url).await?;
        let metadata = conn.metadata().await?;
        let catalog = metadata.current_catalog().expect("missing catalog");
        assert_eq!(catalog.name(), "proj");
        let schema = catalog.current_schema().expect("missing schema");
        assert_eq!(schema.name(), "analytics");
        let users = schema.get("users").expect("missing users table");
        assert!(users.get_column("id").expect("id").not_null());
        assert_eq!(
            users.get_column("tags").map(rsql_driver::Column::data_type),
            Some("ARRAY<STRING>")
        );
        let view = schema.get_view("active_users").expect("missing view");
        assert_eq!(view.columns().count(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_auth_headers_invalid_json_missing_job_ref_and_table_err() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        Mock::given(method("POST"))
            .and(path("/bigquery/v2/projects/proj/queries"))
            .and(header("Authorization", "Bearer my-token"))
            .and(body_string_contains("BAD_JSON"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{invalid"))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/bigquery/v2/projects/proj/queries"))
            .and(body_string_contains("NO_JOB_REF"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jobComplete": false
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj/datasets"))
            .and(header("Authorization", "Bearer my-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "datasets": [{"datasetReference": {"datasetId": "ds1"}}]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/proj/datasets/ds1/tables"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "tables": [{"tableReference": {"tableId": "broken"}, "type": "TABLE"}]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/bigquery/v2/projects/proj/datasets/ds1/tables/broken",
            ))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/bad_json_endpoint"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{invalid"))
            .mount(&mock)
            .await;

        let url = format!(
            "bigquery://{}:{}/proj?scheme=http&access_token=my-token",
            addr.ip(),
            addr.port()
        );
        let mut conn = Connection::new(&url).await?;
        assert!(conn.execute("BAD_JSON", ()).await.is_err());
        assert!(conn.execute("NO_JOB_REF", ()).await.is_err());

        let meta_err = conn
            .metadata()
            .await
            .expect_err("expected describe table error");
        assert!(
            meta_err
                .to_string()
                .contains("failed to describe BigQuery table broken")
        );

        let bad_url = format!("{}/bad_json_endpoint", mock.uri());
        let json_err: Result<serde_json::Value> =
            conn.get_json(&bad_url, &[("pageToken", "t1")]).await;
        assert!(json_err.is_err());
        Ok(())
    }
}
