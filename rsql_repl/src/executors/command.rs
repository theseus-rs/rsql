use crate::commands::{CommandManager, CommandOptions, LoopCondition};
use crate::executors::{Error, Result};
use rsql_core::Configuration;
use rsql_drivers::Connection;
use rsql_formatters::FormatterManager;
use rsql_formatters::writers::Output;
use rustyline::history::DefaultHistory;
use std::fmt;
use std::fmt::Debug;

/// A command executor.
pub(crate) struct CommandExecutor<'a> {
    configuration: &'a mut Configuration,
    command_manager: &'a CommandManager,
    formatter_manager: &'a FormatterManager,
    history: &'a DefaultHistory,
    connection: &'a mut dyn Connection,
    output: &'a mut Output,
}

/// Implementation for [`CommandExecutor`].
impl<'a> CommandExecutor<'a> {
    pub(crate) fn new(
        configuration: &'a mut Configuration,
        command_manager: &'a CommandManager,
        formatter_manager: &'a FormatterManager,
        history: &'a DefaultHistory,
        connection: &'a mut dyn Connection,
        output: &'a mut Output,
    ) -> Self {
        Self {
            configuration,
            command_manager,
            formatter_manager,
            history,
            connection,
            output,
        }
    }

    /// Execute the command and return the loop condition.
    pub(crate) async fn execute(&mut self, command: &str) -> Result<LoopCondition> {
        let input = split_string(command);
        let command_identifier = &self.configuration.command_identifier;
        let command_name = input
            .first()
            .and_then(|command| command.strip_prefix(command_identifier))
            .unwrap_or_default()
            .to_string();
        let locale = &self.configuration.locale;

        let loop_condition = match &self
            .command_manager
            .get_starts_with(locale.as_str(), &command_name)
        {
            Some(command) => {
                let options = CommandOptions {
                    configuration: self.configuration,
                    command_manager: self.command_manager,
                    formatter_manager: self.formatter_manager,
                    connection: self.connection,
                    history: self.history,
                    input,
                    output: self.output,
                };
                command.execute(options).await?
            }
            None => {
                return Err(Error::InvalidCommand {
                    command_name: command_name.clone(),
                });
            }
        };

        Ok(loop_condition)
    }
}

impl Debug for CommandExecutor<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CommandExecutor")
            .field("configuration", &self.configuration)
            .field("command_manager", &self.command_manager)
            .field("formatter_manager", &self.formatter_manager)
            .field("connection", &self.connection)
            .finish()
    }
}

fn find_closing_quote(chars: &[char], start: usize, quote: char) -> Option<usize> {
    let mut i = start + 1;
    while let Some(&ch) = chars.get(i) {
        if quote == '"' && ch == '\\' && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if ch == quote {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn split_string(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut result = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut i = 0;

    while let Some(&ch) = chars.get(i) {
        if ch.is_whitespace() {
            if in_token {
                result.push(std::mem::take(&mut current));
                in_token = false;
            }
            i += 1;
            continue;
        }

        if matches!(ch, '"' | '\'') {
            if let Some(close_idx) = find_closing_quote(&chars, i, ch) {
                in_token = true;
                let mut j = i + 1;
                while j < close_idx {
                    let inner = chars.get(j).copied().unwrap_or_default();
                    if ch == '"'
                        && inner == '\\'
                        && let Some(&next) = chars.get(j + 1)
                        && matches!(next, '"' | '\\')
                    {
                        current.push(next);
                        j += 2;
                        continue;
                    }
                    current.push(inner);
                    j += 1;
                }
                i = close_idx + 1;
                continue;
            }
            // Unclosed quote: keep it literally as part of the token.
            in_token = true;
            current.push(ch);
            i += 1;
            continue;
        }

        if ch == '\\'
            && let Some(&next) = chars.get(i + 1)
            && (next.is_whitespace() || matches!(next, '"' | '\''))
        {
            in_token = true;
            current.push(next);
            i += 2;
            continue;
        }

        in_token = true;
        current.push(ch);
        i += 1;
    }

    if in_token {
        result.push(current);
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_drivers::MockConnection;

    #[tokio::test]
    async fn test_debug() {
        let mut configuration = Configuration::default();
        let command_manager = CommandManager::default();
        let formatter_manager = FormatterManager::default();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();
        let output = &mut Output::default();

        let executor = CommandExecutor::new(
            &mut configuration,
            &command_manager,
            &formatter_manager,
            &history,
            &mut connection,
            output,
        );
        let debug = format!("{executor:?}");
        assert!(debug.contains("CommandExecutor"));
        assert!(debug.contains("configuration"));
        assert!(debug.contains("command_manager"));
        assert!(debug.contains("formatter_manager"));
        assert!(debug.contains("connection"));
    }

    #[tokio::test]
    async fn test_execute_invalid_command() {
        let mut configuration = Configuration::default();
        let command_manager = CommandManager::default();
        let formatter_manager = FormatterManager::default();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();
        let output = &mut Output::default();

        let mut executor = CommandExecutor::new(
            &mut configuration,
            &command_manager,
            &formatter_manager,
            &history,
            &mut connection,
            output,
        );

        let result = executor.execute("foo").await;
        assert!(result.is_err());
    }

    async fn test_execute(command_identifier: &str) -> Result<()> {
        let mut configuration = Configuration {
            bail_on_error: false,
            command_identifier: command_identifier.to_string(),
            ..Default::default()
        };
        let command_manager = CommandManager::default();
        let formatter_manager = FormatterManager::default();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();
        let output = &mut Output::default();

        let mut executor = CommandExecutor::new(
            &mut configuration,
            &command_manager,
            &formatter_manager,
            &history,
            &mut connection,
            output,
        );

        let command = format!("{command_identifier}bail on");
        let result = executor.execute(command.as_str()).await?;
        assert_eq!(result, LoopCondition::Continue);
        assert!(configuration.bail_on_error);
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_default_command_identifier() -> Result<()> {
        test_execute(".").await
    }

    #[tokio::test]
    async fn test_execute_backslash_command_identifier() -> Result<()> {
        test_execute("\\").await
    }

    #[tokio::test]
    async fn test_execute_multiple_character_command_identifier() -> Result<()> {
        test_execute("!!").await
    }

    fn assert_split(input: &str, expected: &[&str]) {
        assert_eq!(split_string(input), expected);
    }

    #[test]
    fn test_split_strings() {
        assert_split(r#"foo "bar baz""#, &["foo", "bar baz"]);
        assert_split(r#"foo "bar'baz""#, &["foo", "bar'baz"]);

        assert_split(r"foo 'bar baz'", &["foo", "bar baz"]);
        assert_split(r#"foo 'bar"baz'"#, &["foo", "bar\"baz"]);

        assert_split(
            r#"foo 'bar baz' "qux quux""#,
            &["foo", "bar baz", "qux quux"],
        );

        assert_split(r#".print "hello, world!""#, &[".print", "hello, world!"]);
        assert_split(r#"\print "hello, world!""#, &["\\print", "hello, world!"]);

        // Standalone and unclosed quote tokens must not panic or truncate
        assert_split(r#".print ""#, &[".print", "\""]);
        assert_split(".sample '", &[".sample", "'"]);
        assert_split(r#".print """#, &[".print", ""]);
        assert_split(r#".print "abc"#, &[".print", "\"abc"]);
        assert_split(r#".print 'abc""#, &[".print", "'abc\""]);
    }
}
