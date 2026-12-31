use crate::commands::{CommandOptions, LoopCondition, Result, ShellCommand};
use async_trait::async_trait;
use rsql_drivers::{MemoryQueryResult, Value};
use rsql_formatters::Results;
use rust_i18n::t;

/// Command to display foreign key information.
#[derive(Debug, Default)]
pub struct Command;

#[async_trait]
impl ShellCommand for Command {
    fn name(&self, locale: &str) -> String {
        t!("foreign_command", locale = locale).to_string()
    }

    fn args(&self, locale: &str) -> String {
        t!("foreign_argument", locale = locale).to_string()
    }

    fn description(&self, locale: &str) -> String {
        t!("foreign_description", locale = locale).to_string()
    }

    async fn execute<'a>(&self, options: CommandOptions<'a>) -> Result<LoopCondition> {
        let start = std::time::Instant::now();
        let output = options.output;
        let metadata = options.connection.metadata().await?;
        let table_filter = options.input.get(1).map(String::as_str);
        let configuration = options.configuration;
        let locale = &configuration.locale;
        let table_label = t!("table", locale = locale).to_string();
        let fk_label = t!("foreign_key_label", locale = locale).to_string();
        let columns_label = t!("foreign_columns_label", locale = locale).to_string();
        let ref_table_label = t!("foreign_referenced_table", locale = locale).to_string();
        let ref_columns_label = t!("foreign_referenced_columns", locale = locale).to_string();
        let inferred_label = t!("foreign_inferred_label", locale = locale).to_string();
        let columns = vec![
            table_label,
            fk_label,
            columns_label,
            ref_table_label,
            ref_columns_label,
            inferred_label,
        ];
        let mut rows = Vec::new();

        if let Some(catalog) = metadata.current_catalog()
            && let Some(schema) = catalog.current_schema()
        {
            let tables = match table_filter {
                Some(table_name) => match schema.get(table_name) {
                    Some(table) => vec![table],
                    None => Vec::new(),
                },
                None => schema.tables().collect(),
            };

            let list_delimiter = t!("list_delimiter", locale = locale);
            for table in tables {
                for fk in table.foreign_keys() {
                    let inferred = if fk.inferred() {
                        t!("yes", locale = locale).to_string()
                    } else {
                        t!("no", locale = locale).to_string()
                    };
                    let row = vec![
                        Value::String(table.name().to_string()),
                        Value::String(fk.name().to_string()),
                        Value::String(fk.columns().join(&*list_delimiter)),
                        Value::String(fk.referenced_table().to_string()),
                        Value::String(fk.referenced_columns().join(&*list_delimiter)),
                        Value::String(inferred),
                    ];
                    rows.push(row);
                }
            }
        }

        let query_result = MemoryQueryResult::new(columns, rows);
        let mut results = Results::Query(Box::pin(query_result));
        let formatter_options = &mut configuration.get_formatter_options();
        let result_format = &configuration.results_format;
        let formatter =
            crate::commands::command::get_formatter(options.formatter_manager, result_format)?;

        formatter_options.elapsed = start.elapsed();
        formatter
            .format(formatter_options, &mut results, output)
            .await?;

        Ok(LoopCondition::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "format-psql")]
    use crate::commands::{CommandManager, CommandOptions, LoopCondition};
    #[cfg(feature = "format-psql")]
    use crate::writers::Output;
    #[cfg(feature = "format-psql")]
    use rsql_core::Configuration;
    #[cfg(feature = "format-psql")]
    use rsql_driver::Catalog;
    #[cfg(feature = "format-psql")]
    use rsql_drivers::{ForeignKey, Metadata, MockConnection, Schema, Table};
    #[cfg(feature = "format-psql")]
    use rsql_formatters::FormatterManager;
    #[cfg(feature = "format-psql")]
    use rustyline::history::DefaultHistory;

    #[test]
    fn test_name() {
        let name = Command.name("en");
        assert_eq!(name, "foreign");
    }

    #[test]
    fn test_args() {
        let args = Command.args("en");
        assert_eq!(args, "[table]");
    }

    #[test]
    fn test_description() {
        let description = Command.description("en");
        assert_eq!(description, "Display the foreign keys");
    }

    #[cfg(feature = "format-psql")]
    #[tokio::test]
    async fn test_execute() -> Result<()> {
        let mut metadata = Metadata::new();
        let mut catalog = Catalog::new("default", true);
        let mut schema = Schema::new("default", true);
        let mut table = Table::new("table1");
        table.add_foreign_key(ForeignKey::new(
            "fk_table1_user",
            vec!["user_id"],
            "users",
            vec!["id"],
            false,
        ));
        schema.add(table);
        catalog.add(schema);
        metadata.add(catalog);

        let mock_connection = &mut MockConnection::new();
        mock_connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        let mut output = Output::default();
        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: mock_connection,
            history: &DefaultHistory::new(),
            input: vec![".foreign".to_string()],
            output: &mut output,
        };

        let result = Command.execute(options).await?;

        assert_eq!(result, LoopCondition::Continue);
        let tables = output.to_string();
        assert!(tables.contains("fk_table1_user"));
        Ok(())
    }

    #[cfg(feature = "format-psql")]
    #[tokio::test]
    async fn test_execute_with_table() -> Result<()> {
        let mut metadata = Metadata::new();
        let mut catalog = Catalog::new("default", true);
        let mut schema = Schema::new("default", true);
        let table_name = "table1";
        let mut table = Table::new(table_name);
        table.add_foreign_key(ForeignKey::new(
            "fk_table1_user",
            vec!["user_id"],
            "users",
            vec!["id"],
            false,
        ));
        schema.add(table);
        catalog.add(schema);
        metadata.add(catalog);

        let mock_connection = &mut MockConnection::new();
        mock_connection
            .expect_metadata()
            .returning(move || Ok(metadata.clone()));
        let mut output = Output::default();
        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: mock_connection,
            history: &DefaultHistory::new(),
            input: vec![".foreign".to_string(), table_name.to_string()],
            output: &mut output,
        };

        let result = Command.execute(options).await?;

        assert_eq!(result, LoopCondition::Continue);
        let tables = output.to_string();
        assert!(tables.contains("fk_table1_user"));
        Ok(())
    }
}
