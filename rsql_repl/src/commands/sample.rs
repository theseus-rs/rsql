use crate::commands::Error::{InvalidOption, MissingArguments};
use crate::commands::schema::DialectStyle;
use crate::commands::{CommandOptions, LoopCondition, Result, ShellCommand};
use async_trait::async_trait;
use rsql_drivers::{ConnectionExt, LimitQueryResult};
use rsql_formatters::Results;
use rust_i18n::t;
use std::time::Instant;

const DEFAULT_SAMPLE_LIMIT: usize = 5;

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
                if parsed == 0 {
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
        let exists = metadata.current_catalog_schema().is_some_and(|schema| {
            schema.get(object_name).is_some() || schema.get_view(object_name).is_some()
        });
        if !exists {
            return Err(InvalidOption {
                command_name: self.name(locale),
                option: object_name.clone(),
            });
        }

        let dialect_style = DialectStyle::from_dialect(options.connection.dialect().as_ref());
        let quoted_table = dialect_style.quote_identifier(object_name);
        let sql = if dialect_style.uses_top_clause() {
            format!("SELECT TOP {limit} * FROM {quoted_table}")
        } else {
            format!("SELECT * FROM {quoted_table} LIMIT {limit}")
        };

        let query_result = match configuration.query_timeout {
            Some(timeout) if !timeout.is_zero() => {
                tokio::time::timeout(timeout, options.connection.query(&sql, &[]))
                    .await
                    .map_err(|_elapsed| {
                        crate::commands::Error::IoError(anyhow::anyhow!(
                            "Sample query timed out after {timeout:?}"
                        ))
                    })??
            }
            _ => options.connection.query(&sql, &[]).await?,
        };

        let limited = LimitQueryResult::new(query_result, limit);
        let mut results = Results::Query(Box::pin(limited));
        let mut formatter_options = configuration.get_formatter_options();
        formatter_options.elapsed = start.elapsed();

        let result_format = &configuration.results_format;
        let formatter = options.formatter_manager.get(result_format).ok_or(
            rsql_formatters::Error::UnknownFormat {
                format: result_format.clone(),
            },
        )?;
        formatter
            .format(&formatter_options, &mut results, output)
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
    use rsql_driver::Catalog;
    use rsql_drivers::{Column, MemoryQueryResult, Metadata, MockConnection, Schema, Table, Value};
    use rsql_formatters::FormatterManager;
    use rustyline::history::DefaultHistory;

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

    #[tokio::test]
    async fn test_sample_queries_table_with_limit() -> anyhow::Result<()> {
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
}
