use crate::commands::Error::CommandDisabled;
use crate::commands::{CommandOptions, LoopCondition, Result, ShellCommand};
use async_trait::async_trait;
use rust_i18n::t;

/// Run an operating system command.
#[derive(Debug, Default)]
pub struct Command;

#[async_trait]
impl ShellCommand for Command {
    fn name(&self, locale: &str) -> String {
        t!("system_command", locale = locale).to_string()
    }

    fn args(&self, locale: &str) -> String {
        t!("system_argument", locale = locale).to_string()
    }

    fn description(&self, locale: &str) -> String {
        t!("system_description", locale = locale).to_string()
    }

    async fn execute<'a>(&self, options: CommandOptions<'a>) -> Result<LoopCondition> {
        if options.configuration.sql_only
            || options.configuration.agent_mode
            || options.configuration.read_only
        {
            return Err(CommandDisabled {
                command_name: self.name(options.configuration.locale.as_str()),
            });
        }

        let default = String::new();
        let command_name = options.input.get(1).unwrap_or(&default);
        let mut command = tokio::process::Command::new(command_name);
        let args = options.input.iter().skip(2);

        command.args(args);

        let output = command.output().await?;
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();

        if !stdout.is_empty() {
            write!(options.output, "{stdout}")?;
        }

        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if !stderr.is_empty() {
            write!(options.output, "{stderr}")?;
        }

        Ok(LoopCondition::Continue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{CommandManager, CommandOptions};
    use crate::writers::Output;
    use rsql_core::Configuration;
    use rsql_drivers::MockConnection;
    use rsql_formatters::FormatterManager;
    use rustyline::history::DefaultHistory;

    #[test]
    fn test_name() {
        let name = Command.name("en");
        assert_eq!(name, "system");
    }

    #[test]
    fn test_args() {
        let args = Command.args("en");
        assert_eq!(args, "<command> [args]");
    }

    #[test]
    fn test_description() {
        let description = Command.description("en");
        assert_eq!(description, "Run an operating system command");
    }

    #[tokio::test]
    async fn test_execute_no_args() -> Result<()> {
        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input: vec![".system".to_string()],
            output: &mut Output::default(),
        };

        let result = Command.execute(options).await;
        assert!(result.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_command_no_args() -> Result<()> {
        let mut output = Output::default();
        #[cfg(windows)]
        let input = vec![
            ".system".to_string(),
            "cmd".to_string(),
            "/C".to_string(),
            "echo.".to_string(),
        ];
        #[cfg(not(windows))]
        let input = vec![".system".to_string(), "echo".to_string()];

        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input,
            output: &mut output,
        };

        let result = Command.execute(options).await?;
        assert_eq!(result, LoopCondition::Continue);
        let command_output = output.to_string().replace("\r\n", "\n");
        assert_eq!(command_output, "\n");
        Ok(())
    }

    #[tokio::test]
    async fn test_command_with_args() -> Result<()> {
        let mut output = Output::default();
        #[cfg(windows)]
        let input = vec![
            ".system".to_string(),
            "cmd".to_string(),
            "/C".to_string(),
            "echo".to_string(),
            "foo".to_string(),
        ];
        #[cfg(not(windows))]
        let input = vec![".system".to_string(), "echo".to_string(), "foo".to_string()];

        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input,
            output: &mut output,
        };

        let result = Command.execute(options).await?;
        assert_eq!(result, LoopCondition::Continue);
        let command_output = output.to_string().replace("\r\n", "\n");
        assert_eq!(command_output, "foo\n");
        Ok(())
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
                input: vec![".system".to_string(), "echo".to_string(), "hi".to_string()],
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
                input: vec![".system".to_string(), "echo".to_string(), "hi".to_string()],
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
                input: vec![".system".to_string(), "echo".to_string(), "hi".to_string()],
                output: &mut Output::default(),
            })
            .await;
        assert!(matches!(result, Err(CommandDisabled { .. })));
    }
}
