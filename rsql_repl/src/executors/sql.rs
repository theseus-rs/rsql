use crate::commands::LoopCondition;
use crate::executors::{Error, Result};
use indicatif::ProgressStyle;
use rsql_core::Configuration;
use rsql_drivers::{Connection, ConnectionExt, LimitQueryResult, StatementMetadata};
use rsql_formatters;
use rsql_formatters::writers::Output;
use rsql_formatters::{FormatterManager, Results};
use std::fmt;
use std::fmt::Debug;
use tracing::{Span, instrument};
use tracing_indicatif::span_ext::IndicatifSpanExt;

/// A SQL executor for interacting with a database.
pub(crate) struct SqlExecutor<'a> {
    configuration: &'a Configuration,
    formatter_manager: &'a FormatterManager,
    connection: &'a mut dyn Connection,
    output: &'a mut Output,
}

/// Implementation for [`SqlExecutor`].
impl<'a> SqlExecutor<'a> {
    pub(crate) fn new(
        configuration: &'a Configuration,
        formatter_manager: &'a FormatterManager,
        connection: &'a mut dyn Connection,
        output: &'a mut Output,
    ) -> Self {
        Self {
            configuration,
            formatter_manager,
            connection,
            output,
        }
    }

    /// Execute SQL.
    pub(crate) async fn execute(&mut self, sql: &str) -> Result<LoopCondition> {
        let start = std::time::Instant::now();
        let result_format = &self.configuration.results_format;
        let Some(formatter) = self.formatter_manager.get(result_format) else {
            return Err(rsql_formatters::Error::UnknownFormat {
                format: result_format.clone(),
            }
            .into());
        };

        let mut options = self.configuration.get_formatter_options();
        let limit = self.configuration.results_limit;
        let active_timeout = self
            .configuration
            .query_timeout
            .filter(|duration| !duration.is_zero());
        let deadline =
            active_timeout.and_then(|duration| tokio::time::Instant::now().checked_add(duration));

        let outcome: Result<()> = {
            let run_query = async {
                let mut results = Self::execute_sql_with_deadline(
                    self.configuration,
                    self.connection,
                    sql,
                    limit,
                    active_timeout,
                    deadline,
                )
                .await?;

                options.elapsed = start.elapsed();
                match (active_timeout, deadline) {
                    (Some(timeout), Some(deadline)) => tokio::time::timeout_at(
                        deadline,
                        formatter.format(&options, &mut results, self.output),
                    )
                    .await
                    .map_err(|_elapsed| Error::QueryTimeout { timeout })??,
                    _ => {
                        formatter
                            .format(&options, &mut results, self.output)
                            .await?;
                    }
                }
                Ok(())
            };
            #[cfg(not(target_family = "wasm"))]
            {
                let ctrl_c = async {
                    if tokio::signal::ctrl_c().await.is_ok() {
                        Err(Error::DriverError(rsql_drivers::Error::cancelled(
                            "Query cancelled by Ctrl+C",
                        )))
                    } else {
                        std::future::pending().await
                    }
                };
                tokio::select! {
                    biased;
                    res = run_query => res,
                    res = ctrl_c => res,
                }
            }
            #[cfg(target_family = "wasm")]
            run_query.await
        };
        if matches!(outcome, Err(Error::QueryTimeout { .. }))
            || matches!(
                &outcome,
                Err(Error::DriverError(err))
                    if matches!(err.kind(), rsql_drivers::ErrorKind::Cancelled(_))
            )
        {
            self.connection.mark_dirty();
        }
        outcome?;
        Ok(LoopCondition::Continue)
    }

    /// Execute the SQL and return the results.
    ///
    /// This function is split out so that it can be instrumented and a visual progress indicator
    /// can be shown without leaving artifacts in the output when the results are formatted.
    #[cfg(test)]
    async fn execute_sql<'c>(
        configuration: &Configuration,
        connection: &'c mut dyn Connection,
        sql: &str,
        limit: usize,
    ) -> Result<Results<'c>> {
        let active_timeout = configuration
            .query_timeout
            .filter(|duration| !duration.is_zero());
        let deadline =
            active_timeout.and_then(|duration| tokio::time::Instant::now().checked_add(duration));
        Self::execute_sql_with_deadline(
            configuration,
            connection,
            sql,
            limit,
            active_timeout,
            deadline,
        )
        .await
    }

    #[instrument(skip(configuration, connection, sql, limit, timeout, deadline))]
    async fn execute_sql_with_deadline<'c>(
        configuration: &Configuration,
        connection: &'c mut dyn Connection,
        sql: &str,
        limit: usize,
        timeout: Option<std::time::Duration>,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<Results<'c>> {
        Span::current().pb_set_style(&ProgressStyle::with_template(
            "{span_child_prefix}{spinner}",
        )?);
        let statement_metadata = connection.parse_sql(sql);
        if configuration.read_only
            && (matches!(
                statement_metadata,
                StatementMetadata::DDL | StatementMetadata::DML
            ) || !connection.is_read_only_sql(sql))
        {
            return Err(Error::ReadOnlyViolation);
        }

        let is_select = matches!(statement_metadata, StatementMetadata::Query);

        let results = if is_select {
            let query_results = match (timeout, deadline) {
                (Some(timeout), Some(deadline)) => {
                    tokio::time::timeout_at(deadline, connection.query(sql, ()))
                        .await
                        .map_err(|_elapsed| Error::QueryTimeout { timeout })??
                }
                _ => connection.query(sql, ()).await?,
            };

            if limit == 0 {
                Results::Query(query_results)
            } else {
                let limit_query_result = LimitQueryResult::new(query_results, limit);
                Results::Query(Box::pin(limit_query_result))
            }
        } else {
            let rows_affected = match (timeout, deadline) {
                (Some(timeout), Some(deadline)) => {
                    tokio::time::timeout_at(deadline, connection.execute(sql, ()))
                        .await
                        .map_err(|_elapsed| Error::QueryTimeout { timeout })??
                }
                _ => connection.execute(sql, ()).await?,
            };
            Results::Execute(rows_affected)
        };

        Ok(results)
    }
}

impl Debug for SqlExecutor<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SqlExecutor")
            .field("configuration", &self.configuration)
            .field("formatter_manager", &self.formatter_manager)
            .field("connection", &self.connection)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_drivers::{MemoryQueryResult, MockConnection};

    #[tokio::test]
    async fn test_debug() {
        let configuration = Configuration::default();
        let formatter_manager = FormatterManager::default();
        let mut connection = MockConnection::new();
        let output = &mut Output::default();

        let executor =
            SqlExecutor::new(&configuration, &formatter_manager, &mut connection, output);
        let debug = format!("{executor:?}");
        assert!(debug.contains("SqlExecutor"));
        assert!(debug.contains("configuration"));
        assert!(debug.contains("formatter_manager"));
        assert!(debug.contains("connection"));
    }

    #[tokio::test]
    async fn test_execute_invalid_formatter() -> Result<()> {
        let configuration = Configuration {
            results_format: "invalid".to_string(),
            ..Default::default()
        };
        let formatter_manager = FormatterManager::default();
        let mut connection = MockConnection::new();
        let sql = "SELECT * FROM foo";
        let connection = &mut connection as &mut dyn Connection;
        let mut output = Output::default();

        let mut executor =
            SqlExecutor::new(&configuration, &formatter_manager, connection, &mut output);
        let result = executor.execute(sql).await;
        assert!(result.is_err());

        Ok(())
    }

    #[cfg(feature = "format-psql")]
    #[tokio::test]
    async fn test_execute() -> Result<()> {
        let configuration = Configuration::default();
        let formatter_manager = FormatterManager::default();
        let mut connection = MockConnection::new();
        let sql = "INSERT INTO foo";
        connection
            .expect_execute()
            .with(sql, vec![])
            .returning(|_, _| Ok(42));
        connection
            .expect_parse_sql()
            .with(sql)
            .returning(|_| StatementMetadata::Unknown);
        let connection = &mut connection as &mut dyn Connection;
        let mut output = Output::default();

        let mut executor =
            SqlExecutor::new(&configuration, &formatter_manager, connection, &mut output);
        let result = executor.execute(sql).await?;

        assert_eq!(result, LoopCondition::Continue);
        let execute_output = output.to_string();
        assert!(execute_output.contains("42"));

        Ok(())
    }

    #[tokio::test]
    async fn test_execute_results_query() -> Result<()> {
        let configuration = Configuration::default();
        let mut connection = MockConnection::new();
        let sql = "SELECT * FROM foo";
        let limit = 42;
        connection
            .expect_parse_sql()
            .with(sql)
            .returning(|_| StatementMetadata::Query);
        connection
            .expect_query()
            .returning(|_, _| Ok(Box::pin(MemoryQueryResult::default())));
        let connection = &mut connection as &mut dyn Connection;

        let results = SqlExecutor::execute_sql(&configuration, connection, sql, limit).await?;
        assert!(results.is_query());

        Ok(())
    }

    #[tokio::test]
    async fn test_execute_results_execute() -> Result<()> {
        let configuration = Configuration::default();
        let mut connection = MockConnection::new();
        let sql = "INSERT INTO foo";
        connection
            .expect_parse_sql()
            .with(sql)
            .returning(|_| StatementMetadata::DML);
        connection
            .expect_execute()
            .with(sql, vec![])
            .returning(|_, _| Ok(42));
        let connection = &mut connection as &mut dyn Connection;

        let results = SqlExecutor::execute_sql(&configuration, connection, sql, 0).await?;
        assert!(results.is_execute());
        if let Results::Execute(results) = results {
            assert_eq!(results, 42);
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_timeout_cancels_queries_and_updates() {
        let timeout = std::time::Duration::from_millis(1);
        let configuration = Configuration {
            query_timeout: Some(timeout),
            ..Default::default()
        };
        for sql in ["SELECT 1", "UPDATE t SET value = 1"] {
            let mut connection = crate::test_utils::PendingConnection;
            let result = SqlExecutor::execute_sql(&configuration, &mut connection, sql, 0).await;
            assert!(
                matches!(result, Err(Error::QueryTimeout { timeout: elapsed }) if elapsed == timeout)
            );
        }
    }

    #[tokio::test]
    async fn test_read_only_blocks_write_statements() {
        let configuration = Configuration {
            read_only: true,
            ..Default::default()
        };
        let mut connection = MockConnection::new();
        let connection = &mut connection as &mut dyn Connection;

        let result = SqlExecutor::execute_sql(
            &configuration,
            connection,
            "DELETE FROM users WHERE id = 1",
            0,
        )
        .await;
        assert!(matches!(result, Err(Error::ReadOnlyViolation)));
    }

    #[tokio::test]
    async fn test_read_only_allows_select() -> Result<()> {
        let configuration = Configuration {
            read_only: true,
            ..Default::default()
        };
        let mut connection = MockConnection::new();
        connection
            .expect_query()
            .returning(|_, _| Ok(Box::pin(MemoryQueryResult::default())));
        let connection = &mut connection as &mut dyn Connection;

        let result = SqlExecutor::execute_sql(&configuration, connection, "SELECT 1", 10).await?;
        assert!(result.is_query());
        Ok(())
    }

    #[cfg(feature = "format-json")]
    #[tokio::test]
    async fn test_execute_timeout_triggers_during_streaming_and_marks_connection_dirty() {
        use rsql_drivers::{ColumnInfo, QueryResult, ResultSchema, Row};
        use std::pin::Pin;
        use std::sync::Arc;
        use std::task::{Context, Poll};

        #[derive(Debug)]
        struct PendingStreamResult {
            schema: Arc<ResultSchema>,
        }

        impl QueryResult for PendingStreamResult {
            fn schema(&self) -> &Arc<ResultSchema> {
                &self.schema
            }

            fn poll_advance(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<rsql_drivers::Result<bool>> {
                Poll::Pending
            }

            fn current_row(&self) -> Option<&dyn Row> {
                None
            }
        }

        let configuration = Configuration {
            results_format: "json".to_string(),
            query_timeout: Some(std::time::Duration::from_millis(15)),
            ..Default::default()
        };
        let formatter_manager = FormatterManager::default();
        let mut connection = MockConnection::new();
        connection
            .expect_parse_sql()
            .returning(|_| StatementMetadata::Query);
        connection.expect_query().returning(|_, _| {
            let schema = ResultSchema::new(vec![ColumnInfo::new("id")]);
            Ok(Box::pin(PendingStreamResult { schema }))
        });
        let mut output = Output::default();

        let result = {
            let conn: &mut dyn Connection = &mut connection;
            let mut executor =
                SqlExecutor::new(&configuration, &formatter_manager, conn, &mut output);
            executor.execute("SELECT id FROM slow_stream").await
        };
        assert!(matches!(result, Err(Error::QueryTimeout { .. })));
        assert!(connection.is_dirty());
    }
}
