use crate::commands::Error::{InvalidOption, MissingArguments};
use crate::commands::schema::DialectStyle;
use crate::commands::{CommandOptions, LoopCondition, Result, ShellCommand};
use async_trait::async_trait;
use rsql_drivers::LimitQueryResult;
use rsql_formatters::Results;
use rust_i18n::t;
use std::time::Instant;

const DEFAULT_SAMPLE_LIMIT: usize = 5;
const MAX_SAMPLE_LIMIT: usize = 10_000;

/// Display sample rows from a table or view in the current schema.
#[derive(Debug, Default)]
pub struct Command;

#[async_trait]
impl ShellCommand for Command {
    fn name(&self, locale: &str) -> String {
        t!("sample_command", locale = locale).to_string()
    }

    fn args(&self, locale: &str) -> String {
        t!("sample_argument", locale = locale).to_string()
    }

    fn description(&self, locale: &str) -> String {
        t!("sample_description", locale = locale).to_string()
    }

    async fn execute<'a>(&self, options: CommandOptions<'a>) -> Result<LoopCondition> {
        let start = Instant::now();
        let configuration = options.configuration;
        let output = options.output;
        let locale = configuration.locale.as_str();

        let Some(object_name) = options.input.get(1) else {
            return Err(MissingArguments {
                command_name: self.name(locale),
                arguments: self.args(locale),
            });
        };

        let limit = match options.input.get(2) {
            Some(raw_limit) => {
                let parsed: usize = raw_limit.parse().map_err(|_error| InvalidOption {
                    command_name: self.name(locale),
                    option: raw_limit.clone(),
                })?;
                if parsed == 0 || parsed > MAX_SAMPLE_LIMIT {
                    return Err(InvalidOption {
                        command_name: self.name(locale),
                        option: raw_limit.clone(),
                    });
                }
                parsed
            }
            None => DEFAULT_SAMPLE_LIMIT,
        };

        let metadata = options.connection.metadata().await?;
        let schema_name = metadata.current_catalog_schema().and_then(|schema| {
            (schema.get(object_name).is_some() || schema.get_view(object_name).is_some())
                .then(|| schema.name().to_string())
        });
        let Some(schema_name) = schema_name else {
            return Err(InvalidOption {
                command_name: self.name(locale),
                option: object_name.clone(),
            });
        };

        let dialect_style = DialectStyle::from_dialect(options.connection.dialect().as_ref());
        let quoted_table = dialect_style.qualify_table(Some(schema_name.as_str()), object_name);
        let sql = if dialect_style.uses_top_clause() {
            format!("SELECT TOP {limit} * FROM {quoted_table}")
        } else {
            format!("SELECT * FROM {quoted_table} LIMIT {limit}")
        };

        let active_timeout = configuration
            .query_timeout
            .filter(|duration| !duration.is_zero());
        let deadline =
            active_timeout.and_then(|duration| tokio::time::Instant::now().checked_add(duration));
        let result_format = &configuration.results_format;
        let formatter =
            crate::commands::command::get_formatter(options.formatter_manager, result_format)?;
        let mut formatter_options = configuration.get_formatter_options();

        crate::commands::command::run_query_with_deadline(
            options.connection,
            &sql,
            active_timeout,
            deadline,
            "Sample",
            async |query_result| {
                let limited = LimitQueryResult::new(query_result, limit);
                let mut results = Results::Query(Box::pin(limited));
                formatter_options.elapsed = start.elapsed();
                formatter
                    .format(&formatter_options, &mut results, output)
                    .await?;
                Ok(())
            },
        )
        .await?;

        Ok(LoopCondition::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{CommandManager, CommandOptions};
    use crate::writers::Output;
    use rsql_core::Configuration;
    #[cfg(feature = "format-json")]
    use rsql_driver::Catalog;
    use rsql_drivers::MockConnection;
    #[cfg(feature = "format-json")]
    use rsql_drivers::{Column, MemoryQueryResult, Metadata, Schema, Table, Value};
    use rsql_formatters::FormatterManager;
    use rustyline::history::DefaultHistory;

    #[test]
    fn test_sample_description() {
        assert_eq!(
            Command.description("en"),
            "Display sample rows from a table or view"
        );
    }

    #[tokio::test]
    async fn test_sample_missing_argument() {
        let mut config = Configuration::default();
        let options = CommandOptions {
            configuration: &mut config,
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input: vec![".sample".to_string()],
            output: &mut Output::default(),
        };
        assert!(matches!(
            Command.execute(options).await,
            Err(MissingArguments { .. })
        ));
    }

    #[cfg(feature = "format-json")]
    #[tokio::test]
    async fn test_sample_queries_table_with_limit() -> Result<()> {
        let mut metadata = Metadata::default();
        let mut catalog = Catalog::new("main", true);
        let mut schema = Schema::new("public", true);
        let mut table = Table::new("users");
        table.add_column(Column::new("id", "INTEGER", true, None));
        table.add_column(Column::new("name", "TEXT", false, None));
        schema.add(table);
        catalog.add(schema);
        metadata.add(catalog);

        let mut connection = MockConnection::new();
        connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        connection.expect_query().returning(|sql, _| {
            assert_eq!(sql, r#"SELECT * FROM "users" LIMIT 2"#);
            Ok(Box::pin(MemoryQueryResult::new(
                vec!["id".to_string(), "name".to_string()],
                vec![
                    vec![Value::I64(1), Value::String("alice".to_string())],
                    vec![Value::I64(2), Value::String("bob".to_string())],
                ],
            )))
        });

        let mut config = Configuration {
            color: false,
            results_footer: false,
            results_format: "json".to_string(),
            ..Default::default()
        };
        let mut output = Output::default();
        let options = CommandOptions {
            configuration: &mut config,
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut connection,
            history: &DefaultHistory::new(),
            input: vec![".sample".to_string(), "users".to_string(), "2".to_string()],
            output: &mut output,
        };

        let result = Command.execute(options).await?;
        assert_eq!(result, LoopCondition::Continue);
        let parsed: serde_json::Value = serde_json::from_str(&output.to_string())?;
        assert_eq!(parsed.as_array().map(Vec::len), Some(2));
        assert_eq!(parsed[0]["name"], "alice");
        Ok(())
    }

    #[cfg(feature = "format-json")]
    #[tokio::test]
    async fn test_sample_edge_cases_and_timeout() {
        assert_ne!(Command.args("en"), "");

        let mut metadata = Metadata::default();
        let mut catalog = Catalog::new("main", true);
        let mut schema = Schema::new("public", true);
        schema.add(Table::new("users"));
        catalog.add(schema);
        metadata.add(catalog);

        let mut config = Configuration {
            color: false,
            results_format: "json".to_string(),
            query_timeout: Some(std::time::Duration::from_secs(5)),
            ..Default::default()
        };

        // Invalid limit and zero limit
        for bad in ["abc", "0"] {
            assert!(
                Command
                    .execute(CommandOptions {
                        configuration: &mut config,
                        command_manager: &CommandManager::default(),
                        formatter_manager: &FormatterManager::default(),
                        connection: &mut MockConnection::new(),
                        history: &DefaultHistory::new(),
                        input: vec![".sample".to_string(), "users".to_string(), bad.to_string()],
                        output: &mut Output::default(),
                    })
                    .await
                    .is_err()
            );
        }

        // Unknown object
        let md_unknown = metadata.clone();
        let mut conn_unknown = MockConnection::new();
        conn_unknown
            .expect_metadata()
            .returning(move || Ok(md_unknown.clone()));
        assert!(
            Command
                .execute(CommandOptions {
                    configuration: &mut config,
                    command_manager: &CommandManager::default(),
                    formatter_manager: &FormatterManager::default(),
                    connection: &mut conn_unknown,
                    history: &DefaultHistory::new(),
                    input: vec![".sample".to_string(), "missing".to_string()],
                    output: &mut Output::default(),
                })
                .await
                .is_err()
        );

        // Default limit + query_timeout
        let mut conn_ok = MockConnection::new();
        conn_ok
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        conn_ok.expect_query().returning(|sql, _| {
            assert_eq!(sql, r#"SELECT * FROM "users" LIMIT 5"#);
            Ok(Box::pin(MemoryQueryResult::new(
                vec!["id".to_string()],
                vec![],
            )))
        });
        let mut out = Output::default();
        Command
            .execute(CommandOptions {
                configuration: &mut config,
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut conn_ok,
                history: &DefaultHistory::new(),
                input: vec![".sample".to_string(), "users".to_string()],
                output: &mut out,
            })
            .await
            .unwrap();
    }

    #[cfg(feature = "format-json")]
    #[tokio::test]
    async fn test_sample_polars_schema_uses_unqualified_table_name() -> Result<()> {
        let mut metadata = Metadata::default();
        let mut catalog = Catalog::new("default", true);
        let mut schema = Schema::new("polars", true);
        let mut table = Table::new("users");
        table.add_column(Column::new("id", "INTEGER", true, None));
        schema.add(table);
        catalog.add(schema);
        metadata.add(catalog);

        let mut connection = MockConnection::new();
        connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        connection.expect_query().returning(|sql, _| {
            assert_eq!(sql, r#"SELECT * FROM "users" LIMIT 5"#);
            Ok(Box::pin(MemoryQueryResult::new(
                vec!["id".to_string()],
                vec![vec![Value::I64(1)]],
            )))
        });

        let mut config = Configuration {
            color: false,
            results_footer: false,
            results_format: "json".to_string(),
            ..Default::default()
        };
        let mut output = Output::default();
        let result = Command
            .execute(CommandOptions {
                configuration: &mut config,
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut connection,
                history: &DefaultHistory::new(),
                input: vec![".sample".to_string(), "users".to_string()],
                output: &mut output,
            })
            .await?;
        assert_eq!(result, LoopCondition::Continue);
        Ok(())
    }
}
