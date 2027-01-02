use crate::config::Config;
use crate::convert::{ColumnKind, to_execution_parameters};
use crate::metadata;
use crate::results::AthenaQueryResult;
use aws_config::AppName;
use aws_sdk_athena::Client;
use aws_sdk_athena::config::timeout::TimeoutConfig;
use aws_sdk_athena::types::{
    ColumnInfo as SdkColumnInfo, ColumnNullable, QueryExecutionContext, QueryExecutionState,
    ResultConfiguration, Row as AthenaSdkRow, StatementType,
};
use file_type::FileType;
use rsql_driver::{
    ColumnInfo, Error, Metadata, Result, ResultSchema, TypedConnection, TypedDriver, ValueRef,
    redact_url,
};
use sqlparser::dialect::{AnsiDialect, Dialect};
use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

const PACKAGE_NAME: &str = env!("CARGO_PKG_NAME");
const INITIAL_POLL_INTERVAL: Duration = Duration::from_millis(200);
const MAX_POLL_INTERVAL: Duration = Duration::from_secs(2);
const DEFAULT_POLL_TIMEOUT: Duration = Duration::from_secs(300);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const OPERATION_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(300);

/// Driver for Amazon Athena using the `aws-sdk-athena` crate.
#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "athena"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let config = Config::from_url(url)?;
        let mut config_loader = aws_config::from_env();
        if let Some(credentials) = config.credentials {
            config_loader = config_loader.credentials_provider(credentials);
        }
        if let Some(region) = config.region {
            config_loader = config_loader.region(region);
        }
        let sdk_config = config_loader.load().await;
        let timeout_config = TimeoutConfig::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .operation_attempt_timeout(OPERATION_ATTEMPT_TIMEOUT)
            .operation_timeout(OPERATION_TIMEOUT)
            .build();
        let mut builder =
            aws_sdk_athena::config::Builder::from(&sdk_config).timeout_config(timeout_config);

        builder.set_app_name(AppName::new(PACKAGE_NAME).ok());
        if let Some(endpoint_url) = config.endpoint_url {
            builder = builder.endpoint_url(endpoint_url);
        }

        let client = Client::from_conf(builder.build());
        Ok(Connection::new(
            url,
            client,
            config.catalog,
            config.database,
            config.workgroup,
            config.output_location,
        ))
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

/// Active Amazon Athena client connection.
pub struct Connection {
    url: String,
    client: Client,
    catalog: String,
    database: Option<String>,
    workgroup: Option<String>,
    output_location: Option<String>,
    poll_timeout: Duration,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .field("catalog", &self.catalog)
            .field("database", &self.database)
            .field("workgroup", &self.workgroup)
            .field("output_location", &self.output_location)
            .finish_non_exhaustive()
    }
}

struct QueryCancelGuard {
    client: Client,
    execution_id: String,
    active: bool,
}

impl Drop for QueryCancelGuard {
    fn drop(&mut self) {
        if self.active
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            let client = self.client.clone();
            let execution_id = self.execution_id.clone();
            handle.spawn(async move {
                drop(
                    client
                        .stop_query_execution()
                        .query_execution_id(execution_id)
                        .send()
                        .await,
                );
            });
        }
    }
}

impl Connection {
    pub(crate) fn new(
        url: &str,
        client: Client,
        catalog: String,
        database: Option<String>,
        workgroup: Option<String>,
        output_location: Option<String>,
    ) -> Self {
        Self {
            url: url.to_string(),
            client,
            catalog,
            database,
            workgroup,
            output_location,
            poll_timeout: DEFAULT_POLL_TIMEOUT,
        }
    }

    async fn stop_execution_best_effort(&self, execution_id: &str) {
        drop(
            self.client
                .stop_query_execution()
                .query_execution_id(execution_id)
                .send()
                .await,
        );
    }

    async fn start_and_wait(
        &self,
        sql: &str,
        params: &[ValueRef<'_>],
    ) -> Result<(String, Option<StatementType>)> {
        let mut ctx_builder = QueryExecutionContext::builder().catalog(&self.catalog);
        if let Some(database) = &self.database {
            ctx_builder = ctx_builder.database(database);
        }

        let mut request = self
            .client
            .start_query_execution()
            .query_string(sql)
            .query_execution_context(ctx_builder.build());

        if let Some(workgroup) = &self.workgroup {
            request = request.work_group(workgroup);
        }
        if let Some(output_location) = &self.output_location {
            request = request.result_configuration(
                ResultConfiguration::builder()
                    .output_location(output_location)
                    .build(),
            );
        }
        if !params.is_empty() {
            request = request.set_execution_parameters(Some(to_execution_parameters(params)?));
        }

        let start_out = request
            .send()
            .await
            .map_err(|error| Error::io(format!("{error:?}")))?;
        let execution_id = start_out
            .query_execution_id()
            .ok_or_else(|| {
                Error::io("Athena StartQueryExecution returned no QueryExecutionId".to_string())
            })?
            .to_string();

        self.wait_for_execution(execution_id).await
    }

    async fn wait_for_execution(
        &self,
        execution_id: String,
    ) -> Result<(String, Option<StatementType>)> {
        let mut cancel_guard = QueryCancelGuard {
            client: self.client.clone(),
            execution_id: execution_id.clone(),
            active: true,
        };
        let started = Instant::now();
        let mut poll_interval = INITIAL_POLL_INTERVAL;

        loop {
            let status_out = self
                .client
                .get_query_execution()
                .query_execution_id(&execution_id)
                .send()
                .await
                .map_err(|error| Error::io(format!("{error:?}")))?;
            let Some(execution) = status_out.query_execution() else {
                return Err(Error::io(
                    "Athena GetQueryExecution returned no QueryExecution".to_string(),
                ));
            };
            let state = execution.status().and_then(|s| s.state());
            match state {
                Some(QueryExecutionState::Succeeded) => {
                    cancel_guard.active = false;
                    return Ok((execution_id, execution.statement_type().cloned()));
                }
                Some(QueryExecutionState::Failed | QueryExecutionState::Cancelled) => {
                    cancel_guard.active = false;
                    let reason = execution
                        .status()
                        .and_then(|s| s.state_change_reason())
                        .unwrap_or("Athena query failed");
                    return Err(Error::io(reason.to_string()));
                }
                Some(QueryExecutionState::Queued | QueryExecutionState::Running) => {
                    let elapsed = started.elapsed();
                    if elapsed >= self.poll_timeout {
                        cancel_guard.active = false;
                        self.stop_execution_best_effort(&execution_id).await;
                        return Err(Error::cancelled("Athena query polling timed out"));
                    }
                    let remaining = self.poll_timeout.saturating_sub(elapsed);
                    tokio::time::sleep(poll_interval.min(remaining)).await;
                    poll_interval = (poll_interval * 2).min(MAX_POLL_INTERVAL);
                }
                None => {
                    cancel_guard.active = false;
                    self.stop_execution_best_effort(&execution_id).await;
                    return Err(Error::io(
                        "Athena GetQueryExecution returned no execution state".to_string(),
                    ));
                }
                Some(other) => {
                    cancel_guard.active = false;
                    self.stop_execution_best_effort(&execution_id).await;
                    return Err(Error::io(format!(
                        "Athena query entered unexpected state: {other:?}"
                    )));
                }
            }
        }
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = AthenaQueryResult;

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
        let (execution_id, statement_type) = self.start_and_wait(sql, params).await?;
        if statement_type == Some(StatementType::Dml) {
            let results = self
                .client
                .get_query_results()
                .query_execution_id(&execution_id)
                .max_results(1)
                .send()
                .await
                .map_err(|error| Error::io(format!("{error:?}")))?;
            if let Some(update_count) = results.update_count()
                && let Ok(count) = u64::try_from(update_count)
            {
                return Ok(count);
            }
        }
        Ok(0)
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let (execution_id, statement_type) = self.start_and_wait(sql, params).await?;
        let first_page = self
            .client
            .get_query_results()
            .query_execution_id(&execution_id)
            .send()
            .await
            .map_err(|error| Error::io(format!("{error:?}")))?;

        let result_set = first_page.result_set;
        let column_infos_sdk: Vec<SdkColumnInfo> = result_set
            .as_ref()
            .and_then(|rs| rs.result_set_metadata())
            .map_or_default(|meta| meta.column_info().to_vec());

        let mut column_infos = Vec::with_capacity(column_infos_sdk.len());
        let mut column_kinds = Vec::with_capacity(column_infos_sdk.len());
        for col in &column_infos_sdk {
            let name = column_label(col);
            let raw_type = col.r#type();
            let kind = ColumnKind::from_athena_type(raw_type);
            let nullable = match col.nullable() {
                Some(ColumnNullable::NotNull) => Some(false),
                Some(ColumnNullable::Nullable) => Some(true),
                _ => None,
            };
            column_infos.push(ColumnInfo::with_type(
                name,
                kind.data_type(),
                raw_type,
                nullable,
            ));
            column_kinds.push(kind);
        }

        let mut rows = result_set.and_then(|rs| rs.rows).unwrap_or_default();
        if is_header_row(rows.first(), &column_infos_sdk, statement_type.as_ref()) {
            let _ = rows.remove(0);
        }

        let schema = ResultSchema::new(column_infos);
        Ok(AthenaQueryResult::new(
            schema,
            column_kinds,
            self.client.clone(),
            execution_id,
            rows,
            first_page.next_token,
        ))
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let mut metadata = Metadata::with_dialect(self.dialect());
        metadata::populate_metadata(
            &mut metadata,
            &self.client,
            &self.catalog,
            self.database.as_deref(),
        )
        .await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(AnsiDialect {})
    }
}

fn column_label(col: &SdkColumnInfo) -> &str {
    col.label()
        .filter(|label| !label.is_empty())
        .unwrap_or_else(|| col.name())
}

fn is_header_row(
    first_row: Option<&AthenaSdkRow>,
    columns: &[SdkColumnInfo],
    statement_type: Option<&StatementType>,
) -> bool {
    let Some(row) = first_row else {
        return false;
    };
    if columns.is_empty() || row.data().len() != columns.len() {
        return false;
    }
    if statement_type == Some(&StatementType::Dml) {
        return true;
    }
    row.data().iter().zip(columns).all(|(datum, col)| {
        let expected = column_label(col);
        datum.var_char_value() == Some(expected)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{
        Driver as DynDriver, QueryResult, QueryResultExt, RowExt, TypedConnectionExt,
    };
    use serde_json::json;
    use std::sync::atomic::{AtomicBool, Ordering};
    use wiremock::matchers::{body_string_contains, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn test_driver_trait_methods() -> Result<()> {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "athena");
        assert_eq!(DynDriver::identifier(&driver), "athena");
        assert_eq!(format!("{driver:?}"), "Driver");

        let file_type = FileType::from_bytes(b"plain");
        assert!(!TypedDriver::supports_file_type(&driver, file_type));
        assert!(!DynDriver::supports_file_type(&driver, file_type));

        let url = "athena://ak:sk@127.0.0.1:5000/default?region=us-east-1&scheme=http";
        let conn = TypedDriver::connect(&driver, url).await?;
        assert_eq!(conn.url(), url);
        assert!(format!("{conn:?}").contains("Connection"));
        assert!(conn.dialect().is_delimited_identifier_start('"'));

        let dyn_conn = DynDriver::connect(&driver, url).await?;
        assert_eq!(dyn_conn.url(), url);
        let default = TypedDriver::connect(&driver, "athena://").await?;
        assert!(default.database.is_none());

        assert!(TypedDriver::connect(&driver, "invalid").await.is_err());
        assert!(DynDriver::connect(&driver, "invalid").await.is_err());
        assert!(
            TypedDriver::connect(
                &driver,
                "athena:///default?region=us-east-1&use_ambient_credentials=false"
            )
            .await
            .is_err()
        );
        assert!(
            TypedDriver::connect(
                &driver,
                "athena://127.0.0.1:5000/default?region=us-east-1&scheme=http&use_ambient_credentials=false"
            )
            .await
            .is_err()
        );
        let explicit_no_ambient = TypedDriver::connect(
            &driver,
            "athena://ak:sk@127.0.0.1:5000/default?region=us-east-1&scheme=http&use_ambient_credentials=false",
        )
        .await?;
        assert!(
            explicit_no_ambient
                .url()
                .contains("use_ambient_credentials=false")
        );
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "exercises polling, paged query results, execute updateCount, and error paths"
    )]
    #[tokio::test]
    async fn test_execute_query_polling_paging_and_errors_mock() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        // StartQueryExecution for SELECT -> exec_q
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("SELECT id, name"))
            .and(body_string_contains("ExecutionParameters"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"QueryExecutionId": "exec_q"})),
            )
            .mount(&mock)
            .await;

        // GetQueryExecution: first RUNNING, then SUCCEEDED
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_q"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "QueryExecution": {
                    "QueryExecutionId": "exec_q",
                    "StatementType": "DML",
                    "Status": {"State": "RUNNING"}
                }
            })))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_q"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "QueryExecution": {
                    "QueryExecutionId": "exec_q",
                    "StatementType": "DML",
                    "Status": {"State": "SUCCEEDED"}
                }
            })))
            .mount(&mock)
            .await;

        // GetQueryResults page 2
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_q/results"))
            .and(query_param("NextToken", "tok2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "ResultSet": {
                    "Rows": [{"Data": [{"VarCharValue": "2"}, {"VarCharValue": "Bob"}]}]
                }
            })))
            .mount(&mock)
            .await;
        // GetQueryResults page 1 (includes Athena header row + 1 data row + NextToken)
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_q/results"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "NextToken": "tok2",
                "ResultSet": {
                    "ResultSetMetadata": {
                        "ColumnInfo": [
                            {"Name": "id", "Label": "id", "Type": "bigint", "Nullable": "NOT_NULL"},
                            {"Name": "name", "Label": "name", "Type": "varchar", "Nullable": "NULLABLE"}
                        ]
                    },
                    "Rows": [
                        {"Data": [{"VarCharValue": "id"}, {"VarCharValue": "name"}]},
                        {"Data": [{"VarCharValue": "1"}, {"VarCharValue": "Alice"}]}
                    ]
                }
            })))
            .mount(&mock)
            .await;

        // Execute DML returning UpdateCount = 3
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("INSERT INTO users"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"QueryExecutionId": "exec_dml"})),
            )
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_dml"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "QueryExecution": {
                    "QueryExecutionId": "exec_dml",
                    "StatementType": "DML",
                    "Status": {"State": "SUCCEEDED"}
                }
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_dml/results"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "UpdateCount": 3,
                "ResultSet": {"Rows": []}
            })))
            .mount(&mock)
            .await;

        // Failed query
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("BAD_QUERY"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"QueryExecutionId": "exec_fail"})),
            )
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_fail"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "QueryExecution": {
                    "QueryExecutionId": "exec_fail",
                    "Status": {
                        "State": "FAILED",
                        "StateChangeReason": "SYNTAX_ERROR"
                    }
                }
            })))
            .mount(&mock)
            .await;

        let url = format!(
            "athena://ak:sk@{}:{}/analytics?region=us-east-1&scheme=http&workgroup=wg1&output_location=s3://bucket/out/",
            addr.ip(),
            addr.port()
        );
        let mut conn = TypedDriver::connect(&Driver, &url).await?;

        let mut qr = conn
            .query("SELECT id, name FROM users WHERE id = ?", (1i64,))
            .await?;
        assert!(format!("{qr:?}").contains("AthenaQueryResult"));
        assert!(qr.current_row().is_none());
        let r1 = qr.next().await?.expect("row 1");
        assert_eq!(r1.get::<i64>(0)?, 1);
        assert_eq!(r1.get::<&str>(1)?, "Alice");
        let r2 = qr.next().await?.expect("row 2");
        assert_eq!(r2.get::<i64>(0)?, 2);
        assert_eq!(r2.get::<&str>(1)?, "Bob");
        assert!(qr.next().await?.is_none());
        drop(qr);

        assert_eq!(conn.execute("INSERT INTO users VALUES (1)", ()).await?, 3);
        assert!(conn.query("BAD_QUERY", ()).await.is_err());

        // Exercise non-DML header detection and empty rows
        assert!(!is_header_row(None, &[], None));
        let col_info = SdkColumnInfo::builder()
            .name("tab_name")
            .label("tab_name")
            .r#type("varchar")
            .build()
            .map_err(Error::io_from)?;
        let header_row = AthenaSdkRow::builder()
            .data(
                aws_sdk_athena::types::Datum::builder()
                    .var_char_value("tab_name")
                    .build(),
            )
            .build();
        let data_row = AthenaSdkRow::builder()
            .data(
                aws_sdk_athena::types::Datum::builder()
                    .var_char_value("users")
                    .build(),
            )
            .build();
        assert!(is_header_row(
            Some(&header_row),
            std::slice::from_ref(&col_info),
            Some(&StatementType::Utility)
        ));
        assert!(!is_header_row(
            Some(&data_row),
            std::slice::from_ref(&col_info),
            Some(&StatementType::Utility)
        ));

        // Exercise GetQueryResults page 2 error path in AthenaQueryResult
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("PAGE_ERR"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"QueryExecutionId": "exec_page_err"})),
            )
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_page_err"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "QueryExecution": {
                    "QueryExecutionId": "exec_page_err",
                    "StatementType": "DML",
                    "Status": {"State": "SUCCEEDED"}
                }
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_page_err/results"))
            .and(query_param("NextToken", "bad_tok"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_page_err/results"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "NextToken": "bad_tok",
                "ResultSet": {
                    "ResultSetMetadata": {
                        "ColumnInfo": [{"Name": "id", "Type": "bigint"}]
                    },
                    "Rows": [{"Data": [{"VarCharValue": "id"}]}]
                }
            })))
            .mount(&mock)
            .await;

        let mut err_qr = conn.query("PAGE_ERR", ()).await?;
        assert!(err_qr.next().await.is_err());
        assert!(err_qr.next().await?.is_none());
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "exercises catalog, database, table, view, partition key, and pagination metadata paths"
    )]
    #[tokio::test]
    async fn test_metadata_full_and_errors_mock() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        Mock::given(method("GET"))
            .and(path("/data-catalogs"))
            .and(query_param("NextToken", "cat_p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "DataCatalogsSummary": [{"CatalogName": "OtherCatalog", "Type": "GLUE"}, {}]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/data-catalogs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "DataCatalogsSummary": [{"CatalogName": "AwsDataCatalog", "Type": "GLUE"}],
                "NextToken": "cat_p2"
            })))
            .mount(&mock)
            .await;

        Mock::given(method("GET"))
            .and(path("/data-catalogs/AwsDataCatalog/databases"))
            .and(query_param("NextToken", "db_p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "DatabaseList": [{"Name": "staging"}]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/data-catalogs/AwsDataCatalog/databases"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "DatabaseList": [{"Name": "analytics"}],
                "NextToken": "db_p2"
            })))
            .mount(&mock)
            .await;

        Mock::given(method("GET"))
            .and(path(
                "/data-catalogs/AwsDataCatalog/databases/analytics/tables",
            ))
            .and(query_param("NextToken", "tbl_p2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "TableMetadataList": [{
                    "Name": "active_users",
                    "TableType": "VIRTUAL_VIEW",
                    "Columns": [{"Name": "id", "Type": "bigint"}]
                }]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/data-catalogs/AwsDataCatalog/databases/analytics/tables",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "NextToken": "tbl_p2",
                "TableMetadataList": [{
                    "Name": "users",
                    "TableType": "EXTERNAL_TABLE",
                    "Columns": [
                        {"Name": "id", "Type": "bigint"},
                        {"Name": "name", "Type": "string"}
                    ],
                    "PartitionKeys": [
                        {"Name": "dt", "Type": "date"}
                    ]
                }]
            })))
            .mount(&mock)
            .await;

        let url = format!(
            "athena://ak:sk@{}:{}/analytics?region=us-east-1&scheme=http",
            addr.ip(),
            addr.port()
        );
        let mut conn = TypedDriver::connect(&Driver, &url).await?;
        let metadata = conn.metadata().await?;
        let catalog = metadata.current_catalog().expect("missing catalog");
        assert_eq!(catalog.name(), "AwsDataCatalog");
        let schema = catalog.current_schema().expect("missing schema");
        assert_eq!(schema.name(), "analytics");
        let users = schema.get("users").expect("missing users table");
        assert_eq!(users.columns().count(), 3);
        assert_eq!(
            users.get_column("dt").map(rsql_driver::Column::data_type),
            Some("date")
        );
        let view = schema.get_view("active_users").expect("missing view");
        assert_eq!(view.columns().count(), 1);

        // Verify 400 error on ListTableMetadata propagates
        let mock_err = MockServer::start().await;
        let err_addr = mock_err.address();
        Mock::given(method("GET"))
            .and(path("/data-catalogs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "DataCatalogsSummary": [{"CatalogName": "AwsDataCatalog", "Type": "GLUE"}]
            })))
            .mount(&mock_err)
            .await;
        Mock::given(method("GET"))
            .and(path("/data-catalogs/AwsDataCatalog/databases"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "DatabaseList": [{"Name": "analytics"}]
            })))
            .mount(&mock_err)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/data-catalogs/AwsDataCatalog/databases/analytics/tables",
            ))
            .respond_with(
                ResponseTemplate::new(400)
                    .insert_header("x-amzn-errortype", "InvalidRequestException")
                    .set_body_json(json!({"Message": "denied"})),
            )
            .mount(&mock_err)
            .await;

        let err_url = format!(
            "athena://ak:sk@{}:{}/?region=us-east-1&scheme=http",
            err_addr.ip(),
            err_addr.port()
        );
        let mut err_conn = TypedDriver::connect(&Driver, &err_url).await?;
        assert!(err_conn.metadata().await.is_err());
        Ok(())
    }

    fn watch_skipped_database() -> Result<Arc<AtomicBool>> {
        let logged = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&logged);
        env_logger::Builder::new()
            .parse_filters("rsql_driver_athena::metadata=debug")
            .is_test(true)
            .format(move |_, record| {
                let message = record.args().to_string();
                observed.fetch_or(
                    message.contains("skipping Athena table metadata")
                        && message.contains("analytics")
                        && message.contains("501"),
                    Ordering::Release,
                );
                Ok(())
            })
            .try_init()
            .map_err(Error::io_from)?;
        Ok(logged)
    }

    #[tokio::test]
    async fn test_athena_edge_cases_and_501_metadata_skip() -> Result<()> {
        // Test is_header_row edge cases directly
        assert!(!is_header_row(None, &[], None));
        let row = AthenaSdkRow::builder().build();
        assert!(!is_header_row(Some(&row), &[], None));

        // Missing QueryExecutionId from StartQueryExecution
        let mock = MockServer::start().await;
        let addr = mock.address();
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("NO_EXEC_ID"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&mock)
            .await;
        // Missing QueryExecution from GetQueryExecution
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("NO_EXEC_OBJ"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"QueryExecutionId": "q_empty"})),
            )
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/q_empty"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&mock)
            .await;
        // Query with empty result set + calling next() twice to cover done==true
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("EMPTY_RES"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"QueryExecutionId": "q_ok"})),
            )
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/q_ok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "QueryExecution": {
                    "QueryExecutionId": "q_ok",
                    "StatementType": "DML",
                    "Status": {"State": "SUCCEEDED"}
                }
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/q_ok/results"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&mock)
            .await;
        // Metadata: catalog not in ListDataCatalogs + 501 skipped cleanly
        Mock::given(method("GET"))
            .and(path("/data-catalogs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "DataCatalogsSummary": []
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/data-catalogs/AwsDataCatalog/databases"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "DatabaseList": [{"Name": "analytics"}]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path(
                "/data-catalogs/AwsDataCatalog/databases/analytics/tables",
            ))
            .respond_with(ResponseTemplate::new(501).set_body_string("Not Implemented"))
            .mount(&mock)
            .await;

        let url = format!(
            "athena://ak:sk@{}:{}/analytics?region=us-east-1&scheme=http&workgroup=wg1&output_location=s3://b/p",
            addr.ip(),
            addr.port()
        );
        let mut conn = TypedDriver::connect(&Driver, &url).await?;
        assert!(conn.execute("NO_EXEC_ID", ()).await.is_err());
        assert!(conn.execute("NO_EXEC_OBJ", ()).await.is_err());
        let mut empty = conn.query("EMPTY_RES", ()).await?;
        assert!(empty.next().await?.is_none());
        assert!(empty.next().await?.is_none());
        drop(empty);

        // The SDK endpoint may not implement ListTableMetadata. Verify that
        // the skipped database is still identified in the debug diagnostic.
        let logged = watch_skipped_database()?;
        let meta = conn.metadata().await?;
        assert!(meta.current_catalog().is_some());
        assert!(logged.load(Ordering::Acquire));
        Ok(())
    }

    #[tokio::test]
    async fn test_athena_api_error_propagation() -> Result<()> {
        let err_400 = |msg: &str| {
            ResponseTemplate::new(400)
                .insert_header("x-amzn-errortype", "InvalidRequestException")
                .set_body_json(json!({"Message": msg}))
        };

        let err_mock = MockServer::start().await;
        let err_addr = err_mock.address();
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("START_ERR"))
            .respond_with(err_400("bad start"))
            .mount(&err_mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("STATUS_ERR"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"QueryExecutionId": "q_st_err"})),
            )
            .mount(&err_mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/q_st_err"))
            .respond_with(err_400("bad status"))
            .mount(&err_mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("RESULTS_ERR"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"QueryExecutionId": "q_res_err"})),
            )
            .mount(&err_mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/q_res_err"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "QueryExecution": {
                    "QueryExecutionId": "q_res_err",
                    "Status": {"State": "SUCCEEDED"}
                }
            })))
            .mount(&err_mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/q_res_err/results"))
            .respond_with(err_400("bad results"))
            .mount(&err_mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/data-catalogs"))
            .respond_with(err_400("bad catalogs"))
            .mount(&err_mock)
            .await;

        let err_url = format!(
            "athena://ak:sk@{}:{}/?region=us-east-1&scheme=http",
            err_addr.ip(),
            err_addr.port()
        );
        let mut err_conn = TypedDriver::connect(&Driver, &err_url).await?;
        assert!(err_conn.execute("START_ERR", ()).await.is_err());
        assert!(err_conn.execute("STATUS_ERR", ()).await.is_err());
        assert!(err_conn.query("RESULTS_ERR", ()).await.is_err());
        assert!(err_conn.metadata().await.is_err());

        // ListDatabases error propagation
        let db_err_mock = MockServer::start().await;
        let db_err_addr = db_err_mock.address();
        Mock::given(method("GET"))
            .and(path("/data-catalogs"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "DataCatalogsSummary": [{"CatalogName": "AwsDataCatalog", "Type": "GLUE"}]
            })))
            .mount(&db_err_mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/data-catalogs/AwsDataCatalog/databases"))
            .respond_with(err_400("bad dbs"))
            .mount(&db_err_mock)
            .await;
        let db_err_url = format!(
            "athena://ak:sk@{}:{}/analytics?region=us-east-1&scheme=http",
            db_err_addr.ip(),
            db_err_addr.port()
        );
        let mut db_err_conn = TypedDriver::connect(&Driver, &db_err_url).await?;
        assert!(db_err_conn.metadata().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_athena_missing_state_timeout_and_debug_redaction() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        // Missing state returns Err instead of looping forever
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("MISSING_STATE"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"QueryExecutionId": "exec_none"})),
            )
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_none"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "QueryExecution": {
                    "QueryExecutionId": "exec_none",
                    "Status": {}
                }
            })))
            .mount(&mock)
            .await;

        // Permanently RUNNING query times out and issues StopQueryExecution
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("HANG_FOREVER"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"QueryExecutionId": "exec_hang"})),
            )
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_hang"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "QueryExecution": {
                    "QueryExecutionId": "exec_hang",
                    "Status": {"State": "RUNNING"}
                }
            })))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/query-executions/exec_hang/stop"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&mock)
            .await;

        // Empty NextToken terminates pagination cleanly
        Mock::given(method("POST"))
            .and(path("/query-executions"))
            .and(body_string_contains("EMPTY_TOKEN"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"QueryExecutionId": "exec_empty_tok"})),
            )
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_empty_tok"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "QueryExecution": {
                    "QueryExecutionId": "exec_empty_tok",
                    "StatementType": "DML",
                    "Status": {"State": "SUCCEEDED"}
                }
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/query-executions/exec_empty_tok/results"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "NextToken": "",
                "ResultSet": {
                    "ResultSetMetadata": {"ColumnInfo": [{"Name": "x", "Type": "integer"}]},
                    "Rows": [
                        {"Data": [{"VarCharValue": "x"}]},
                        {"Data": [{"VarCharValue": "42"}]}
                    ]
                }
            })))
            .mount(&mock)
            .await;

        let url = format!(
            "athena://my_ak:super_secret_key@{}:{}/analytics?region=us-east-1&scheme=http&session_token=secret_sess",
            addr.ip(),
            addr.port()
        );
        let mut conn = TypedDriver::connect(&Driver, &url).await?;
        let debug_str = format!("{conn:?}");
        assert!(!debug_str.contains("super_secret_key"));
        assert!(!debug_str.contains("secret_sess"));

        assert!(conn.execute("MISSING_STATE", ()).await.is_err());

        conn.poll_timeout = Duration::from_millis(60);
        let err = conn
            .execute("HANG_FOREVER", ())
            .await
            .expect_err("expected polling timeout");
        assert!(err.to_string().contains("timed out"));

        conn.poll_timeout = DEFAULT_POLL_TIMEOUT;
        let mut qr = conn.query("EMPTY_TOKEN", ()).await?;
        let row = qr.next().await?.expect("expected 1 row");
        assert_eq!(row.get::<i32>(0)?, 42);
        assert!(qr.next().await?.is_none());
        Ok(())
    }
}
