use crate::config::Config;
use crate::convert::{ColumnSpec, to_query_parameters};
use crate::metadata;
use crate::results::{BigQueryQueryResult, PageClient, QueryResponse};
use file_type::FileType;
use rsql_driver::{
    ColumnInfo, Error, Metadata, Result, ResultSchema, TypedConnection, TypedDriver, ValueRef,
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value as JsonValue, json};
use sqlparser::dialect::{BigQueryDialect, Dialect};
use std::future::{Future, ready};
use std::sync::Arc;
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Driver for Google `BigQuery` using the `BigQuery` REST API v2.
#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "bigquery"
    }

    fn connect(&self, url: &str) -> impl Future<Output = Result<Self::Connection>> + Send {
        ready(Connection::new(url))
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

/// Active Google `BigQuery` REST connection.
#[derive(Debug)]
pub struct Connection {
    url: String,
    config: Config,
    client: reqwest::Client,
}

impl Connection {
    /// Creates a new `BigQuery` connection from an rsql `bigquery://` URL.
    ///
    /// # Errors
    /// Returns an error if the URL, credentials file, or HTTP client configuration is invalid.
    pub fn new(url: &str) -> Result<Self> {
        let config = Config::from_url(url)?;
        let client = reqwest::Client::builder()
            .build()
            .map_err(|error| Error::io(error.to_string()))?;
        Ok(Self {
            url: url.to_string(),
            config,
            client,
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

    fn page_client(&self) -> PageClient {
        PageClient {
            client: self.client.clone(),
            base_url: self.config.base_url.clone(),
            project: self.config.project.clone(),
            location: self.config.location.clone(),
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
            request = request.header("Authorization", header);
        }
        let response = request
            .send()
            .await
            .map_err(|error| Error::io(error.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(Error::io(format!("BigQuery HTTP {status}: {body}")));
        }
        response
            .json::<T>()
            .await
            .map_err(|error| Error::io(format!("failed to parse BigQuery response: {error}")))
    }

    async fn run_query(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<QueryResponse> {
        let url = format!(
            "{}/bigquery/v2/projects/{}/queries",
            self.config.base_url, self.config.project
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
            request = request.header("Authorization", header);
        }
        let response = request
            .send()
            .await
            .map_err(|error| Error::io(error.to_string()))?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(Error::io(format!("BigQuery HTTP {status}: {text}")));
        }
        let mut parsed: QueryResponse = response
            .json()
            .await
            .map_err(|error| Error::io(format!("failed to parse BigQuery response: {error}")))?;
        parsed.check_errors()?;

        while !parsed.job_complete {
            let Some(job_ref) = &parsed.job_reference else {
                return Err(Error::io(
                    "incomplete BigQuery job response missing jobReference".to_string(),
                ));
            };
            tokio::time::sleep(POLL_INTERVAL).await;
            parsed = self
                .page_client()
                .get_query_results(job_ref.job_id.clone(), None)
                .await?;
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
        let job_id = response.job_reference.map(|r| r.job_id);
        Ok(BigQueryQueryResult::new(
            schema,
            specs,
            self.page_client(),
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
        let mut conn = Connection::new(&url)?;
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
        let mut conn = Connection::new(&url)?;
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
            "bigquery://{}:{}/proj/ds1?scheme=http&access_token=my-token",
            addr.ip(),
            addr.port()
        );
        let mut conn = Connection::new(&url)?;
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
