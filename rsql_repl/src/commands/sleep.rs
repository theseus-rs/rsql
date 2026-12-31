use crate::commands::Error::{CommandDisabled, InvalidOption};
use crate::commands::{CommandOptions, Error, LoopCondition, Result, ShellCommand};
use async_trait::async_trait;
use rust_i18n::t;
use std::time::Duration;

const MAX_SLEEP_SECONDS: f64 = 86_400.0;

/// Command to sleep for a given number of seconds.
#[derive(Debug, Default)]
pub struct Command;

#[async_trait]
impl ShellCommand for Command {
    fn name(&self, locale: &str) -> String {
        t!("sleep_command", locale = locale).to_string()
    }

    fn args(&self, locale: &str) -> String {
        t!("sleep_argument", locale = locale).to_string()
    }

    fn description(&self, locale: &str) -> String {
        t!("sleep_description", locale = locale).to_string()
    }

    async fn execute<'a>(&self, options: CommandOptions<'a>) -> Result<LoopCondition> {
        let locale = options.configuration.locale.as_str();
        if options.configuration.sql_only || options.configuration.agent_mode {
            return Err(CommandDisabled {
                command_name: self.name(locale),
            });
        }

        let duration = match options.input.get(1) {
            Some(seconds) => {
                let secs = seconds.parse::<f64>().map_err(|error| InvalidOption {
                    command_name: self.name(locale),
                    option: format!("{error:?}"),
                })?;
                if !secs.is_finite() || secs < 0.0 || secs > MAX_SLEEP_SECONDS {
                    return Err(InvalidOption {
                        command_name: self.name(locale),
                        option: seconds.clone(),
                    });
                }
                Duration::try_from_secs_f64(secs).map_err(|error| InvalidOption {
                    command_name: self.name(locale),
                    option: error.to_string(),
                })?
            }
            None => Duration::from_secs(1),
        };

        let effective_duration = options
            .configuration
            .query_timeout
            .filter(|timeout| !timeout.is_zero())
            .map_or(duration, |timeout| duration.min(timeout));

        #[cfg(not(target_family = "wasm"))]
        {
            let ctrl_c = async {
                if tokio::signal::ctrl_c().await.is_ok() {
                    Err(Error::IoError("Sleep interrupted by Ctrl+C".to_string()))
                } else {
                    std::future::pending().await
                }
            };
            tokio::select! {
                () = tokio::time::sleep(effective_duration) => {}
                res = ctrl_c => {
                    return res;
                }
            }
        }
        #[cfg(target_family = "wasm")]
        tokio::time::sleep(effective_duration).await;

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
    use std::time::Instant;

    #[test]
    fn test_name() {
        let name = Command.name("en");
        assert_eq!(name, "sleep");
    }

    #[test]
    fn test_args() {
        let args = Command.args("en");
        assert_eq!(args, "[seconds]");
    }

    #[test]
    fn test_description() {
        let description = Command.description("en");
        assert_eq!(
            description,
            "Sleep for a specified number of seconds (default: 1)"
        );
    }

    #[tokio::test]
    async fn test_execute_no_args() -> Result<()> {
        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input: vec![".sleep".to_string()],
            output: &mut Output::default(),
        };

        let start = Instant::now();
        let _ = Command.execute(options).await?;
        let elapsed = start.elapsed();

        assert!(elapsed.as_millis() > 500);
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_sleep_500_millis() -> Result<()> {
        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &DefaultHistory::new(),
            input: vec![".sleep".to_string(), ".5".to_string()],
            output: &mut Output::default(),
        };

        let start = Instant::now();
        let _ = Command.execute(options).await?;
        let elapsed = start.elapsed();

        assert!(elapsed.as_millis() > 250);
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
            input: vec![".sleep".to_string(), "foo".to_string()],
            output: &mut Output::default(),
        };
        assert!(Command.execute(options).await.is_err());

        // MEDIUM-4: disabled in agent mode and capped by query_timeout
        let mut agent_cfg = Configuration {
            agent_mode: true,
            ..Default::default()
        };
        let agent_res = Command
            .execute(CommandOptions {
                configuration: &mut agent_cfg,
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut MockConnection::new(),
                history: &DefaultHistory::new(),
                input: vec![".sleep".to_string(), "1".to_string()],
                output: &mut Output::default(),
            })
            .await;
        assert!(matches!(agent_res, Err(CommandDisabled { .. })));

        let mut timeout_cfg = Configuration {
            query_timeout: Some(Duration::from_millis(20)),
            ..Default::default()
        };
        let start = Instant::now();
        let cap_res = Command
            .execute(CommandOptions {
                configuration: &mut timeout_cfg,
                command_manager: &CommandManager::default(),
                formatter_manager: &FormatterManager::default(),
                connection: &mut MockConnection::new(),
                history: &DefaultHistory::new(),
                input: vec![".sleep".to_string(), "60".to_string()],
                output: &mut Output::default(),
            })
            .await;
        assert!(cap_res.is_ok());
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}
