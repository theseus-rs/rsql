use crate::config::Config;
use crate::convert::{ColumnKind, format_sql_literal};
use crate::metadata;
use crate::results::{PageClient, StatementResponse, TrinoQueryResult};
use file_type::FileType;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::header::HeaderMap;
use rsql_driver::{
    ColumnInfo, Error, Metadata, Result, ResultSchema, TypedConnection, TypedDriver, ValueRef,
};
use sqlparser::dialect::{AnsiDialect, Dialect};
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::sync::Arc;

const PREPARED_STATEMENT_NAME: &str = "rsql_stmt";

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
#[derive(Debug)]
pub struct Connection {
    url: String,
    config: Config,
    client: reqwest::Client,
    catalog: Option<String>,
    schema: Option<String>,
    session_properties: BTreeMap<String, String>,
}

impl Connection {
    /// Creates a new Trino connection from an rsql `trino://` URL.
    ///
    /// # Errors
    /// Returns an error if the URL or HTTP client configuration is invalid.
    pub fn new(url: &str) -> Result<Self> {
        let config = Config::from_url(url)?;
        let client = reqwest::Client::builder().build().map_err(Error::io_from)?;
        let catalog = config.catalog.clone();
        let schema = config.schema.clone();
        Ok(Self {
            url: url.to_string(),
            config,
            client,
            catalog,
            schema,
            session_properties: BTreeMap::new(),
        })
    }

    pub(crate) fn current_catalog(&self) -> Option<&str> {
        self.catalog.as_deref()
    }

    pub(crate) fn current_schema(&self) -> Option<&str> {
        self.schema.as_deref()
    }

    fn page_client(&self) -> PageClient {
        PageClient {
            client: self.client.clone(),
            user: self.config.user.clone(),
            auth: self.config.auth.clone(),
        }
    }

    async fn submit_statement(
        &mut self,
        sql: &str,
        params: &[ValueRef<'_>],
    ) -> Result<StatementResponse> {
        let statement_url = format!("{}/v1/statement", self.config.base_url);
        let mut request = self
            .client
            .post(&statement_url)
            .header("X-Trino-User", &self.config.user)
            .header("X-Trino-Source", &self.config.source);

        if let Some(catalog) = &self.catalog {
            request = request.header("X-Trino-Catalog", catalog);
        }
        if let Some(schema) = &self.schema {
            request = request.header("X-Trino-Schema", schema);
        }
        if let Some(time_zone) = &self.config.time_zone {
            request = request.header("X-Trino-Time-Zone", time_zone);
        }
        if !self.session_properties.is_empty() {
            let joined = self
                .session_properties
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(",");
            request = request.header("X-Trino-Session", joined);
        }
        if let Some(auth_header) = self.config.auth.header_value() {
            request = request.header("Authorization", auth_header);
        }

        let body = if params.is_empty() {
            sql.to_string()
        } else {
            let encoded_sql = utf8_percent_encode(sql, NON_ALPHANUMERIC).to_string();
            request = request.header(
                "X-Trino-Prepared-Statement",
                format!("{PREPARED_STATEMENT_NAME}={encoded_sql}"),
            );
            let args: Vec<String> = params.iter().map(format_sql_literal).collect();
            format!(
                "EXECUTE {PREPARED_STATEMENT_NAME} USING {}",
                args.join(", ")
            )
        };

        let response = request.body(body).send().await.map_err(Error::io_from)?;
        let status = response.status();
        let headers = response.headers().clone();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(Error::io(format!("Trino HTTP {status}: {text}")));
        }
        self.apply_response_headers(&headers);
        let parsed: StatementResponse = response
            .json()
            .await
            .map_err(|error| Error::io(format!("failed to parse Trino response: {error}")))?;
        parsed.check_error()?;
        Ok(parsed)
    }

    fn apply_response_headers(&mut self, headers: &HeaderMap) {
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
            if let Ok(entry) = value.to_str()
                && let Some((key, val)) = entry.split_once('=')
            {
                self.session_properties
                    .insert(key.trim().to_string(), val.trim().to_string());
            }
        }
        for value in headers.get_all("X-Trino-Clear-Session") {
            if let Ok(key) = value.to_str() {
                self.session_properties.remove(key.trim());
            }
        }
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

        while let Some(next_uri) = response.next_uri {
            let (next_response, headers) = self.page_client().fetch_page(next_uri).await?;
            self.apply_response_headers(&headers);
            if next_response.update_count.is_some() {
                update_count = next_response.update_count;
            }
            response = next_response;
        }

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

        while response.columns.is_none() {
            let Some(next_uri) = response.next_uri else {
                break;
            };
            let (next_response, headers) = self.page_client().fetch_page(next_uri).await?;
            self.apply_response_headers(&headers);
            response = next_response;
        }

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
        assert_eq!(conn.current_catalog(), Some("iceberg"));
        assert_eq!(conn.current_schema(), Some("analytics"));
        assert!(conn.session_properties.is_empty());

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
        assert_eq!(conn.current_catalog(), Some("hive"));
        assert_eq!(conn.current_schema(), Some("analytics"));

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
            reqwest::header::HeaderValue::from_bytes(&[0xff]).unwrap(),
        );
        conn.apply_response_headers(&headers);
        assert_eq!(conn.execute_refs("DELETE FROM example", &[]).await?, 2);
        assert!(conn.session_properties.is_empty());
        Ok(())
    }
}
