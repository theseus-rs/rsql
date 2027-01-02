use crate::commands::Error::CommandDisabled;
use crate::commands::command::create_command_output_file;
use crate::commands::{CommandOptions, LoopCondition, Result, ShellCommand};
use async_trait::async_trait;
#[cfg(not(target_family = "wasm"))]
use rsql_formatters::writers::ClipboardWriter;
use rsql_formatters::writers::{FanoutWriter, FileWriter, StdoutWriter};
use rust_i18n::t;

/// Command to output results to a file and the console.
#[derive(Debug, Default)]
pub struct Command;

#[async_trait]
impl ShellCommand for Command {
    fn name(&self, locale: &str) -> String {
        t!("tee_command", locale = locale).to_string()
    }

    fn args(&self, locale: &str) -> String {
        let clipboard = t!("tee_clipboard", locale = locale);
        let file = t!("tee_file", locale = locale);
        t!(
            "tee_argument",
            locale = locale,
            clipboard = clipboard,
            file = file
        )
        .to_string()
    }

    fn description(&self, locale: &str) -> String {
        t!("tee_description", locale = locale).to_string()
    }

    async fn execute<'a>(&self, options: CommandOptions<'a>) -> Result<LoopCondition> {
        let locale = options.configuration.locale.as_str();
        if options.configuration.sql_only {
            return Err(CommandDisabled {
                command_name: self.name(locale),
            });
        }
        let clipboard = t!("tee_clipboard", locale = locale).to_string();
        let option = options.input.get(1).cloned().unwrap_or_default();

        if option.is_empty() {
            options.output.try_set(Box::new(StdoutWriter))?;
            return Ok(LoopCondition::Continue);
        }

        if options.configuration.agent_mode || options.configuration.read_only {
            return Err(CommandDisabled {
                command_name: self.name(locale),
            });
        }

        #[cfg(not(target_family = "wasm"))]
        if option == clipboard {
            let clipboard_writer = ClipboardWriter::try_new()?;
            let writer =
                FanoutWriter::new(vec![Box::new(StdoutWriter), Box::new(clipboard_writer)]);
            options.output.try_set(Box::new(writer))?;
            return Ok(LoopCondition::Continue);
        }

        #[cfg(target_family = "wasm")]
        let _ = clipboard;

        let file = create_command_output_file(option.as_str()).await?;
        let writer = FanoutWriter::new(vec![
            Box::new(StdoutWriter),
            Box::new(FileWriter::new(file)),
        ]);
        options.output.try_set(Box::new(writer))?;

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
    use tempfile::NamedTempFile;

    #[test]
    fn test_name() {
        let name = Command.name("en");
        assert_eq!(name, "tee");
    }

    #[test]
    fn test_args() {
        let args = Command.args("en");
        assert_eq!(args, "[clipboard|<file>]");
    }

    #[test]
    fn test_description() {
        let description = Command.description("en");
        assert_eq!(
            description,
            "Output contents to the system clipboard or a file, and the console"
        );
    }

    #[tokio::test]
    async fn test_execute_no_args() -> Result<()> {
        let mut output = Output::default();
        assert_eq!(output.to_string(), "");
        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input: vec![".tee".to_string()],
            output: &mut output,
        };

        let result = Command.execute(options).await?;
        assert_eq!(output.to_string(), "stdout");
        assert_eq!(result, LoopCondition::Continue);
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    #[tokio::test]
    async fn test_execute_set_clipboard() -> Result<()> {
        let mut output = Output::default();
        assert_eq!(output.to_string(), "");
        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input: vec![".tee".to_string(), "clipboard".to_string()],
            output: &mut output,
        };

        let result = Command.execute(options).await?;
        let output_debug = format!("{output:?}");
        assert!(output_debug.contains("StdoutWriter"));
        assert!(output_debug.contains("ClipboardWriter"));
        assert_eq!(result, LoopCondition::Continue);
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_set_file() -> Result<()> {
        let mut output = Output::default();
        assert_eq!(output.to_string(), "");
        let file = NamedTempFile::new()?;
        let path = file.as_ref().to_string_lossy().to_string();
        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input: vec![".tee".to_string(), path.clone()],
            output: &mut output,
        };

        let result = Command.execute(options).await?;
        assert!(output.to_string().contains("stdout"));
        assert!(output.to_string().contains("File"));
        assert_eq!(result, LoopCondition::Continue);
        Ok(())
    }

    #[tokio::test]
    async fn test_file_tee_disabled_in_agent_and_read_only_modes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("blocked.txt").to_string_lossy().to_string();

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
                input: vec![".tee".to_string(), path.clone()],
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
                input: vec![".tee".to_string(), path],
                output: &mut Output::default(),
            })
            .await;
        assert!(matches!(result, Err(CommandDisabled { .. })));
        Ok(())
    }
}
