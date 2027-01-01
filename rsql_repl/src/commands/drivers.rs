use crate::commands::{CommandOptions, LoopCondition, Result, ShellCommand};
use async_trait::async_trait;
use rsql_driver::DriverManager;
use rust_i18n::t;

/// Command to display the available drivers.
#[derive(Debug, Default)]
pub struct Command;

#[async_trait]
impl ShellCommand for Command {
    fn name(&self, locale: &str) -> String {
        t!("drivers_command", locale = locale).to_string()
    }

    fn description(&self, locale: &str) -> String {
        t!("drivers_description", locale = locale).to_string()
    }

    async fn execute<'a>(&self, options: CommandOptions<'a>) -> Result<LoopCondition> {
        let locale = options.configuration.locale.as_str();
        let list_delimiter = t!("list_delimiter", locale = locale).to_string();
        let drivers: String = DriverManager::drivers()?
            .iter()
            .map(|driver| driver.identifier().to_string())
            .collect::<Vec<_>>()
            .join(list_delimiter.as_str());
        let drivers_setting = t!("drivers_setting", locale = locale, drivers = drivers).to_string();
        writeln!(options.output, "{drivers_setting}")?;

        Ok(LoopCondition::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::LoopCondition;
    use crate::commands::{CommandManager, CommandOptions};
    use crate::writers::Output;
    use rsql_core::Configuration;
    use rsql_drivers::MockConnection;
    use rsql_formatters::FormatterManager;
    use rustyline::history::DefaultHistory;

    #[test]
    fn test_name() {
        let name = Command.name("en");
        assert_eq!(name, "drivers");
    }

    #[test]
    fn test_description() {
        let description = Command.description("en");
        assert_eq!(description, "Display available data drivers");
    }

    #[expect(
        clippy::too_many_lines,
        reason = "verifies formatted output across all registered drivers"
    )]
    #[tokio::test]
    async fn test_execute() -> Result<()> {
        rsql_drivers::DriverManager::initialize()?;
        let test_driver = crate::test_utils::register_test_driver()?;
        let mut output = Output::default();
        let configuration = &mut Configuration {
            locale: "en".to_string(),
            ..Default::default()
        };
        let options = CommandOptions {
            configuration,
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input: vec![".drivers".to_string()],
            output: &mut output,
        };

        let result = Command.execute(options).await?;

        assert_eq!(result, LoopCondition::Continue);
        let drivers_output = output.to_string();
        let drivers: Vec<&str> = vec![
            #[cfg(feature = "driver-arrow")]
            "arrow",
            #[cfg(feature = "driver-athena")]
            "athena",
            #[cfg(feature = "driver-avro")]
            "avro",
            #[cfg(feature = "driver-bigquery")]
            "bigquery",
            #[cfg(feature = "driver-brotli")]
            "brotli",
            #[cfg(feature = "driver-bzip2")]
            "bzip2",
            #[cfg(feature = "driver-cassandra")]
            "cassandra",
            #[cfg(feature = "driver-clickhouse")]
            "clickhouse",
            #[cfg(feature = "driver-cockroachdb")]
            "cockroachdb",
            #[cfg(feature = "driver-cratedb")]
            "cratedb",
            #[cfg(feature = "driver-csv")]
            "csv",
            #[cfg(feature = "driver-databricks")]
            "databricks",
            #[cfg(feature = "driver-delimited")]
            "delimited",
            #[cfg(feature = "driver-duckdb")]
            "duckdb",
            #[cfg(feature = "driver-dynamodb")]
            "dynamodb",
            #[cfg(feature = "driver-excel")]
            "excel",
            #[cfg(feature = "driver-file")]
            "file",
            #[cfg(feature = "driver-flightsql")]
            "flightsql",
            #[cfg(feature = "driver-fwf")]
            "fwf",
            #[cfg(feature = "driver-gzip")]
            "gzip",
            #[cfg(feature = "driver-h2")]
            "h2",
            #[cfg(feature = "driver-http")]
            "http",
            #[cfg(feature = "driver-https")]
            "https",
            #[cfg(feature = "driver-jdbc")]
            "jdbc",
            #[cfg(feature = "driver-json")]
            "json",
            #[cfg(feature = "driver-jsonl")]
            "jsonl",
            #[cfg(feature = "driver-lz4")]
            "lz4",
            #[cfg(feature = "driver-mariadb")]
            "mariadb",
            #[cfg(feature = "driver-mysql")]
            "mysql",
            #[cfg(feature = "driver-ods")]
            "ods",
            #[cfg(feature = "driver-orc")]
            "orc",
            #[cfg(feature = "driver-parquet")]
            "parquet",
            #[cfg(feature = "driver-postgresql")]
            "postgres",
            #[cfg(feature = "driver-postgresql")]
            "postgresql",
            #[cfg(feature = "driver-redshift")]
            "redshift",
            #[cfg(feature = "driver-rusqlite")]
            "rusqlite",
            #[cfg(feature = "driver-s3")]
            "s3",
            #[cfg(feature = "driver-scylladb")]
            "scylladb",
            #[cfg(feature = "driver-snowflake")]
            "snowflake",
            #[cfg(feature = "driver-sqlite")]
            "sqlite",
            #[cfg(feature = "driver-sqlserver")]
            "sqlserver",
            test_driver,
            #[cfg(feature = "driver-trino")]
            "trino",
            #[cfg(feature = "driver-tsv")]
            "tsv",
            #[cfg(feature = "driver-xml")]
            "xml",
            #[cfg(feature = "driver-xz")]
            "xz",
            #[cfg(feature = "driver-yaml")]
            "yaml",
            #[cfg(feature = "driver-zstd")]
            "zstd",
        ];

        let available_drivers = drivers.join(", ");

        assert_eq!(
            drivers_output,
            format!("Drivers: {available_drivers}\n").as_str()
        );
        Ok(())
    }
}
