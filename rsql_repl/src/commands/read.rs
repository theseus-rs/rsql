use crate::commands::Error::{CommandDisabled, InvalidOption};
use crate::commands::command::read_command_file_bounded;
use crate::commands::{CommandOptions, Error, LoopCondition, Result, ShellCommand};
use crate::executors::Executor;
use async_trait::async_trait;
use rust_i18n::t;

const MAX_READ_DEPTH: usize = 16;

tokio::task_local! {
    static READ_DEPTH: usize;
}

/// Command to read a SQL file and execute it.
#[derive(Debug, Default)]
pub struct Command;

#[async_trait]
impl ShellCommand for Command {
    fn name(&self, locale: &str) -> String {
        t!("read_command", locale = locale).to_string()
    }

    fn args(&self, locale: &str) -> String {
        t!("read_argument", locale = locale).to_string()
    }

    fn description(&self, locale: &str) -> String {
        t!("read_description", locale = locale).to_string()
    }

    async fn execute<'a>(&self, options: CommandOptions<'a>) -> Result<LoopCondition> {
        let locale = options.configuration.locale.as_str();
        if options.configuration.sql_only
            || options.configuration.agent_mode
            || options.configuration.read_only
        {
            return Err(CommandDisabled {
                command_name: self.name(locale),
            });
        }

        let current_depth = READ_DEPTH.try_with(|depth| *depth).unwrap_or(0);
        if current_depth >= MAX_READ_DEPTH {
            return Err(Error::IoError(format!(
                "Maximum .read nesting depth ({MAX_READ_DEPTH}) exceeded"
            )));
        }

        let file = options.input.get(1).cloned().unwrap_or_default();
        let contents = match read_command_file_bounded(file.as_str()).await {
            Ok(contents) => contents,
            Err(error) => {
                return Err(InvalidOption {
                    command_name: self.name(locale),
                    option: error.to_string(),
                });
            }
        };

        let mut executor = Executor::new(
            options.configuration,
            options.command_manager,
            options.formatter_manager,
            options.history,
            options.connection,
            options.output,
        );

        match READ_DEPTH
            .scope(current_depth + 1, executor.execute(contents.as_str()))
            .await
        {
            Ok(loop_condition) => Ok(loop_condition),
            Err(error) => Err(match error {
                crate::executors::Error::CommandError(cmd_err) => cmd_err,
                crate::executors::Error::DriverError(drv_err) => Error::DriverError(drv_err),
                crate::executors::Error::FormatError(fmt_err) => Error::FormatterError(fmt_err),
                crate::executors::Error::QueryTimeout { timeout } => Error::QueryTimeout {
                    label: "Read".to_string(),
                    timeout,
                },
                crate::executors::Error::CommandDisabled { command } => CommandDisabled {
                    command_name: command,
                },
                other => Error::IoError(other.to_string()),
            }),
        }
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
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_name() {
        let name = Command.name("en");
        assert_eq!(name, "read");
    }

    #[test]
    fn test_args() {
        let args = Command.args("en");
        assert_eq!(args, "<file>");
    }

    #[test]
    fn test_description() {
        let description = Command.description("en");
        assert_eq!(description, "Read and execute SQL and commands from a file");
    }

    #[tokio::test]
    async fn test_execute_no_args() {
        let mut output = Output::default();
        let configuration = &mut Configuration::default();
        let options = CommandOptions {
            configuration,
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input: vec![".read".to_string()],
            output: &mut output,
        };

        assert!(Command.execute(options).await.is_err());
    }

    #[tokio::test]
    async fn test_execute_read_file() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        write!(file, ".locale de")?;
        let path = file.as_ref().to_string_lossy().to_string();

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
            input: vec![".read".to_string(), path],
            output: &mut Output::default(),
        };

        let result = Command.execute(options).await?;

        assert_eq!(result, LoopCondition::Continue);
        assert_eq!(configuration.locale, "de".to_string());
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_error() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        write!(file, ".exit not_a_number")?;
        let path = file.as_ref().to_str().expect("Invalid path");

        let configuration = &mut Configuration::default();
        let connection = &mut MockConnection::new();
        let options = CommandOptions {
            configuration,
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection,
            history: &DefaultHistory::new(),
            input: vec![".read".to_string(), path.to_string()],
            output: &mut Output::default(),
        };

        assert!(Command.execute(options).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_invalid_option() {
        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input: vec![".read".to_string(), "foo".to_string()],
            output: &mut Output::default(),
        };
        assert!(Command.execute(options).await.is_err());
    }

    #[tokio::test]
    async fn test_disabled_in_agent_and_sql_only_modes() {
        let mut agent_config = Configuration {
            agent_mode: true,
            ..Default::default()
        };
        let result = Command
            .execute(CommandOptions {
                configuration: &mut agent_config,
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut MockConnection::new(),
                history: &DefaultHistory::new(),
                input: vec![".read".to_string(), "foo.sql".to_string()],
                output: &mut Output::default(),
            })
            .await;
        assert!(matches!(result, Err(CommandDisabled { .. })));

        let mut sql_only_config = Configuration {
            sql_only: true,
            ..Default::default()
        };
        let result = Command
            .execute(CommandOptions {
                configuration: &mut sql_only_config,
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut MockConnection::new(),
                history: &DefaultHistory::new(),
                input: vec![".read".to_string(), "foo.sql".to_string()],
                output: &mut Output::default(),
            })
            .await;
        assert!(matches!(result, Err(CommandDisabled { .. })));

        let mut read_only_config = Configuration {
            read_only: true,
            ..Default::default()
        };
        let result = Command
            .execute(CommandOptions {
                configuration: &mut read_only_config,
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut MockConnection::new(),
                history: &DefaultHistory::new(),
                input: vec![".read".to_string(), "foo.sql".to_string()],
                output: &mut Output::default(),
            })
            .await;
        assert!(matches!(result, Err(CommandDisabled { .. })));
    }

    #[tokio::test]
    async fn test_recursive_read_hits_depth_limit() -> Result<()> {
        let mut file = NamedTempFile::new()?;
        let path = file.as_ref().to_string_lossy().to_string();
        write!(file, ".read \"{path}\"")?;

        let result = Command
            .execute(CommandOptions {
                configuration: &mut Configuration::default(),
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut MockConnection::new(),
                history: &DefaultHistory::new(),
                input: vec![".read".to_string(), path],
                output: &mut Output::default(),
            })
            .await;
        let err = result.expect_err("expected max depth error");
        assert!(err.to_string().contains("Maximum .read nesting depth"));
        Ok(())
    }
}
