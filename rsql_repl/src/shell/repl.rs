use crate::commands::{CommandManager, LoopCondition, ShellCommand, help};
use crate::executors;
use crate::executors::Executor;
use crate::shell::Result;
use crate::shell::ShellArgs;
use crate::shell::helper::ReplHelper;
use colored::Colorize;
use rsql_core::{Configuration, EditMode};
use rsql_drivers::{Connection, DriverManager};
use rsql_formatters::writers::Output;
use rsql_formatters::{FormatterManager, Highlighter};
use rustyline::config::Configurer;
use rustyline::error::ReadlineError;
use rustyline::history::{DefaultHistory, FileHistory};
use rustyline::{ColorMode, CompletionType, Editor};
use std::fmt::Debug;
use tracing::error;

/// A builder for creating a [`Shell`].
///
/// # Examples
///
/// ```
/// use rsql_core::Configuration;
/// use rsql_repl::shell::ShellBuilder;
/// use rsql_repl::writers::Output;
///
/// let configuration = Configuration {
///     color: false,
///     ..Default::default()
/// };
/// let shell = ShellBuilder::default()
///     .with_configuration(configuration)
///     .with_output(Output::default())
///     .build();
///
/// assert!(!shell.configuration.color);
/// ```
#[derive(Debug, Default)]
pub struct ShellBuilder {
    shell: Shell,
}

/// Builder methods for [`ShellBuilder`].
impl ShellBuilder {
    /// Set the configuration for the shell.
    #[must_use]
    pub fn with_configuration(mut self, configuration: Configuration) -> Self {
        self.shell.configuration = configuration;
        self
    }

    /// Set the command manager for the shell.
    #[must_use]
    pub fn with_command_manager(mut self, command_manager: CommandManager) -> Self {
        self.shell.command_manager = command_manager;
        self
    }

    /// Set the formatter manager for the shell.
    #[must_use]
    pub fn with_formatter_manager(mut self, formatter_manager: FormatterManager) -> Self {
        self.shell.formatter_manager = formatter_manager;
        self
    }

    /// Set the output for the shell.
    #[must_use]
    pub fn with_output(mut self, output: Output) -> Self {
        self.shell.output = output;
        self
    }

    /// Build the shell.
    #[must_use]
    pub fn build(self) -> Shell {
        self.shell
    }
}

/// A shell for interacting with a database.
#[derive(Debug, Default)]
pub struct Shell {
    /// Application configuration used by the shell.
    pub configuration: Configuration,
    /// Manager containing the active REPL commands.
    pub command_manager: CommandManager,
    /// Manager containing the available result formatters.
    pub formatter_manager: FormatterManager,
    /// Output sink where query results and command output are written.
    pub output: Output,
}

/// Shell implementation.
impl Shell {
    /// Execute the shell with the provided arguments.
    ///
    /// # Errors
    ///
    /// Returns an error if the shell fails to execute.
    pub async fn execute(&mut self, args: &ShellArgs) -> Result<i32> {
        DriverManager::initialize()?;
        let mut binding = DriverManager::connect_with_metadata_cache(args.url.as_str()).await?;
        let connection = binding.as_mut();
        let input = if let Some(file) = &args.file {
            Some(file.clone().contents()?)
        } else if !args.commands.is_empty() {
            Some(args.commands.join("\n"))
        } else {
            None
        };

        let exit_code = if let Some(input) = input {
            match self
                .evaluate(connection, &DefaultHistory::new(), input.clone())
                .await
            {
                Ok(LoopCondition::Continue) => 0,
                Ok(LoopCondition::Exit(exit_code)) => exit_code,
                Err(_) => 1,
            }
        } else {
            self.repl(connection).await?
        };

        connection.close().await?;
        Ok(exit_code)
    }

    async fn editor(
        &self,
        history_file: &str,
        connection: &mut dyn Connection,
    ) -> Result<Editor<ReplHelper, FileHistory>> {
        let helper = ReplHelper::with_connection(&self.configuration, connection).await?;
        let mut editor = Editor::<ReplHelper, FileHistory>::new()?;
        if self.configuration.color {
            editor.set_color_mode(ColorMode::Forced);
        } else {
            editor.set_color_mode(ColorMode::Disabled);
        }
        match self.configuration.edit_mode {
            EditMode::Emacs => editor.set_edit_mode(rustyline::EditMode::Emacs),
            EditMode::Vi => editor.set_edit_mode(rustyline::EditMode::Vi),
        }
        editor.set_completion_type(CompletionType::Circular);
        editor.set_helper(Some(helper));

        if self.configuration.history {
            if let Err(error) = editor.load_history(history_file) {
                tracing::debug!("Failed to load history: {error}");
            }
            editor.set_history_ignore_dups(self.configuration.history_ignore_dups)?;

            if self.configuration.history_limit > 0 {
                editor.set_max_history_size(self.configuration.history_limit)?;
            }
        }

        Ok(editor)
    }

    /// Run the Read-Eval-Print Loop (REPL) for the shell.
    async fn repl(&mut self, connection: &mut dyn Connection) -> Result<i32> {
        let history_file = match &self.configuration.history_file {
            Some(file) => String::from(file.to_string_lossy()),
            None => String::new(),
        };
        let mut editor = self.editor(history_file.as_str(), connection).await?;
        let mut snapshot = EditorConfigSnapshot::from_config(&self.configuration);

        loop {
            let locale = self.configuration.locale.as_str();
            let prompt = t!(
                "prompt",
                locale = locale,
                program_name = self.configuration.program_name,
            );

            let loop_condition = match editor.readline(prompt.as_ref()) {
                Ok(line) => {
                    let loop_condition = match &self
                        .evaluate(connection, editor.history(), line.clone())
                        .await
                    {
                        Ok(LoopCondition::Continue) => LoopCondition::Continue,
                        Ok(LoopCondition::Exit(exit_code)) => LoopCondition::Exit(*exit_code),
                        Err(_error) => LoopCondition::Exit(1),
                    };

                    if self.configuration.history {
                        if let Err(error) = editor.add_history_entry(line.as_str()) {
                            tracing::debug!("Failed to add history entry: {error}");
                        }
                        editor.save_history(history_file.as_str())?;
                    }

                    if matches!(loop_condition, LoopCondition::Continue) {
                        self.sync_editor(
                            &mut editor,
                            history_file.as_str(),
                            connection,
                            &mut snapshot,
                        )
                        .await?;
                    }

                    loop_condition
                }
                Err(error) => self.handle_readline_error(&error),
            };

            if let LoopCondition::Exit(exit_code) = loop_condition {
                return Ok(exit_code);
            }
        }
    }

    async fn sync_editor(
        &self,
        editor: &mut Editor<ReplHelper, FileHistory>,
        history_file: &str,
        connection: &mut dyn Connection,
        snapshot: &mut EditorConfigSnapshot,
    ) -> Result<()> {
        let metadata = connection.metadata().await?;
        if let Some(helper) = editor.helper_mut() {
            helper.completer.set_metadata(metadata);
            if snapshot.smart_completions != self.configuration.smart_completions {
                helper
                    .completer
                    .set_smart_completions(self.configuration.smart_completions);
                snapshot.smart_completions = self.configuration.smart_completions;
            }
            if snapshot.color != self.configuration.color
                || snapshot.theme != self.configuration.theme
            {
                let options = self.configuration.get_formatter_options();
                helper.highlighter = Highlighter::new(&options, "sql");
                snapshot.theme.clone_from(&self.configuration.theme);
            }
        }
        if snapshot.color != self.configuration.color {
            editor.set_color_mode(if self.configuration.color {
                ColorMode::Forced
            } else {
                ColorMode::Disabled
            });
            snapshot.color = self.configuration.color;
        }
        if snapshot.edit_mode != self.configuration.edit_mode {
            match self.configuration.edit_mode {
                EditMode::Emacs => editor.set_edit_mode(rustyline::EditMode::Emacs),
                EditMode::Vi => editor.set_edit_mode(rustyline::EditMode::Vi),
            }
            snapshot.edit_mode = self.configuration.edit_mode;
        }
        if self.configuration.history {
            if snapshot.history {
                if snapshot.history_ignore_dups != self.configuration.history_ignore_dups {
                    editor.set_history_ignore_dups(self.configuration.history_ignore_dups)?;
                }
                if snapshot.history_limit != self.configuration.history_limit
                    && self.configuration.history_limit > 0
                {
                    editor.set_max_history_size(self.configuration.history_limit)?;
                }
            } else {
                if let Err(error) = editor.load_history(history_file) {
                    tracing::debug!("Failed to load history: {error}");
                }
                editor.set_history_ignore_dups(self.configuration.history_ignore_dups)?;
                if self.configuration.history_limit > 0 {
                    editor.set_max_history_size(self.configuration.history_limit)?;
                }
            }
        }
        snapshot.history = self.configuration.history;
        snapshot.history_ignore_dups = self.configuration.history_ignore_dups;
        snapshot.history_limit = self.configuration.history_limit;
        Ok(())
    }

    #[expect(
        clippy::print_stderr,
        reason = "REPL writes user-facing readline errors to stderr"
    )]
    fn handle_readline_error(&self, error: &ReadlineError) -> LoopCondition {
        if matches!(error, ReadlineError::Interrupted) {
            return LoopCondition::Exit(0);
        }

        let locale = self.configuration.locale.as_str();
        let mut error_string = t!("error", locale = locale).to_string();
        let error_message = format!("{error:?}");
        if self.configuration.color {
            error_string = error_string.red().to_string();
        }
        eprintln!(
            "{}",
            t!(
                "error_format",
                locale = locale,
                error = error_string.red(),
                message = error_message,
            )
        );
        error!(error_message);
        LoopCondition::Exit(1)
    }

    /// Evaluate the input line and return the loop condition.
    #[expect(
        clippy::print_stderr,
        reason = "REPL writes user-facing execution errors to stderr"
    )]
    async fn evaluate(
        &mut self,
        connection: &mut dyn Connection,
        history: &DefaultHistory,
        line: String,
    ) -> Result<LoopCondition> {
        let mut executor = Executor::new(
            &mut self.configuration,
            &self.command_manager,
            &self.formatter_manager,
            history,
            connection,
            &mut self.output,
        );
        let result = executor.execute(line.as_str()).await;

        if let Err(executors::Error::InvalidCommand { command_name }) = &result
            && self.invalid_command_help_available(command_name.clone())?
        {
            return Ok(LoopCondition::Continue);
        }

        match result {
            Ok(loop_condition) => Ok(loop_condition),
            Err(error) => {
                if self.configuration.agent_mode {
                    let message = error.to_string();
                    let escaped = message
                        .replace('\\', "\\\\")
                        .replace('"', "\\\"")
                        .replace('\n', "\\n")
                        .replace('\r', "\\r");
                    eprintln!("{{\"error\":\"{escaped}\"}}");
                } else {
                    let locale = self.configuration.locale.as_str();
                    let mut error_string = t!("error", locale = locale).to_string();
                    let error_message = format!("{error:?}");
                    if self.configuration.color {
                        error_string = error_string.red().to_string();
                    }
                    eprintln!(
                        "{}",
                        t!(
                            "error_format",
                            locale = locale,
                            error = error_string.red(),
                            message = error_message,
                        )
                    );
                }

                if self.configuration.bail_on_error {
                    Err(error.into())
                } else {
                    Ok(LoopCondition::Continue)
                }
            }
        }
    }

    fn invalid_command_help_available(&mut self, mut invalid_command: String) -> Result<bool> {
        let locale = self.configuration.locale.as_str();
        let mut help_command = help::Command.name(locale);

        if self
            .command_manager
            .get(locale, help_command.as_str())
            .is_none()
        {
            return Ok(false);
        }

        let command_identifier = &self.configuration.command_identifier;
        help_command = format!("{command_identifier}{help_command}");
        invalid_command = format!("{command_identifier}{invalid_command}");

        if self.configuration.color {
            invalid_command = invalid_command.bold().to_string();
            help_command = help_command.bold().to_string();
        }

        let error_message = t!(
            "invalid_command",
            locale = locale,
            invalid_command = invalid_command,
            help_command = help_command,
        );

        let mut error_string = t!("error", locale = locale).to_string();
        if self.configuration.color {
            error_string = error_string.red().to_string();
        }
        writeln!(
            self.output,
            "{}",
            t!(
                "error_format",
                locale = locale,
                error = error_string.red(),
                message = error_message,
            )
        )?;

        Ok(true)
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "tracks independent boolean configuration flags for incremental editor reconfiguration"
)]
struct EditorConfigSnapshot {
    color: bool,
    edit_mode: EditMode,
    theme: String,
    smart_completions: bool,
    history: bool,
    history_ignore_dups: bool,
    history_limit: usize,
}

impl EditorConfigSnapshot {
    fn from_config(configuration: &Configuration) -> Self {
        Self {
            color: configuration.color,
            edit_mode: configuration.edit_mode,
            theme: configuration.theme.clone(),
            smart_completions: configuration.smart_completions,
            history: configuration.history,
            history_ignore_dups: configuration.history_ignore_dups,
            history_limit: configuration.history_limit,
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use rsql_drivers::{Metadata, MockConnection, MockDriver};
    use rustyline::history::DefaultHistory;
    use std::sync::Arc;

    #[test]
    fn test_shell_builder() {
        let configuration = Configuration {
            bail_on_error: true,
            ..Default::default()
        };
        let command_manager = CommandManager::new();
        let formatter_manager = FormatterManager::new([]);
        let output = Output::default();
        let shell = ShellBuilder::default()
            .with_configuration(configuration)
            .with_command_manager(command_manager)
            .with_formatter_manager(formatter_manager)
            .with_output(output)
            .build();

        assert!(shell.configuration.bail_on_error);
        assert!(shell.command_manager.iter().next().is_none());
        assert!(shell.formatter_manager.iter().next().is_none());
    }

    #[test]
    fn test_shell_debug() {
        let shell = ShellBuilder::default().build();
        let debug = format!("{shell:?}");
        assert!(debug.contains("Shell"));
        assert!(debug.contains("configuration"));
        assert!(debug.contains("command_manager"));
        assert!(debug.contains("formatter_manager"));
    }

    #[test]
    fn test_handle_readline_interrupted() {
        let shell = ShellBuilder::default().build();

        assert_eq!(
            shell.handle_readline_error(&ReadlineError::Interrupted),
            LoopCondition::Exit(0)
        );
    }

    #[tokio::test]
    async fn test_execute() -> anyhow::Result<()> {
        let configuration = Configuration {
            bail_on_error: false,
            ..Default::default()
        };
        let driver_identifier = "test-driver";
        let mut mock_driver = MockDriver::new();
        mock_driver
            .expect_identifier()
            .returning(|| driver_identifier);
        mock_driver.expect_supports_file_type().returning(|_| false);
        mock_driver.expect_connect().returning(|_| {
            let mut mock_connection = MockConnection::new();
            mock_connection.expect_close().returning(|| Ok(()));
            Ok(Box::new(mock_connection))
        });
        DriverManager::add(Arc::new(mock_driver))?;
        let mut shell = ShellBuilder::default()
            .with_configuration(configuration)
            .build();
        let args = ShellArgs {
            url: format!("{driver_identifier}://"),
            commands: vec![".bail on".to_string()],
            ..Default::default()
        };

        assert_eq!(0, shell.execute(&args).await?);

        assert!(shell.configuration.bail_on_error);
        Ok(())
    }

    async fn test_editor(color: bool) -> anyhow::Result<()> {
        let configuration = Configuration {
            bail_on_error: false,
            color,
            history: false,
            ..Default::default()
        };
        let shell = ShellBuilder::default()
            .with_configuration(configuration)
            .build();
        let mut connection = MockConnection::new();
        connection
            .expect_metadata()
            .with()
            .returning(|| Ok(Metadata::default()));
        let editor = shell.editor("history.txt", &mut connection).await?;
        drop(editor);
        Ok(())
    }

    #[tokio::test]
    async fn test_editor_color_true() -> anyhow::Result<()> {
        test_editor(true).await
    }

    #[tokio::test]
    async fn test_editor_color_false() -> anyhow::Result<()> {
        test_editor(false).await
    }

    #[tokio::test]
    async fn test_evaluate() -> anyhow::Result<()> {
        let configuration = Configuration {
            bail_on_error: false,
            ..Default::default()
        };
        let mut shell = ShellBuilder::default()
            .with_configuration(configuration)
            .build();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();

        let result = shell
            .evaluate(&mut connection, &history, ".bail on".to_string())
            .await?;

        assert_eq!(result, LoopCondition::Continue);
        assert!(shell.configuration.bail_on_error);
        Ok(())
    }

    async fn test_eval_invalid_command(
        bail: bool,
        command_manager: CommandManager,
    ) -> anyhow::Result<()> {
        let configuration = Configuration {
            bail_on_error: bail,
            ..Default::default()
        };
        let mut shell = ShellBuilder::default()
            .with_configuration(configuration)
            .with_command_manager(command_manager)
            .build();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();

        let result = shell
            .evaluate(&mut connection, &history, ".foo".to_string())
            .await;

        if bail {
            assert!(result.is_err());
        } else {
            assert_eq!(result?, LoopCondition::Continue);
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_evaluate_invalid_command() -> anyhow::Result<()> {
        test_eval_invalid_command(false, CommandManager::default()).await
    }

    #[tokio::test]
    async fn test_evaluate_invalid_command_help_not_available_no_bail() -> anyhow::Result<()> {
        test_eval_invalid_command(false, CommandManager::new()).await
    }

    #[tokio::test]
    async fn test_evaluate_invalid_command_help_not_available_bail() -> anyhow::Result<()> {
        test_eval_invalid_command(true, CommandManager::new()).await
    }

    #[test]
    fn test_invalid_command_help_available_returns_true() -> anyhow::Result<()> {
        let configuration = Configuration {
            color: true,
            locale: "en".to_string(),
            ..Default::default()
        };
        let mut shell = ShellBuilder::default()
            .with_configuration(configuration)
            .build();

        let invalid_command = "foo".to_string();
        assert!(shell.invalid_command_help_available(invalid_command)?);

        let output = shell.output.to_string();
        assert!(output.contains(".foo"));
        assert!(output.contains(".help"));
        Ok(())
    }

    #[test]
    fn test_invalid_command_help_available_returns_false() -> anyhow::Result<()> {
        let mut shell = ShellBuilder::default()
            .with_command_manager(CommandManager::new())
            .build();
        let invalid_command = "foo".to_string();

        assert!(!shell.invalid_command_help_available(invalid_command)?);
        Ok(())
    }

    #[tokio::test]
    async fn test_repl_editor_history_vi_errors_and_agent_mode() {
        // Editor with Vi mode and history enabled
        let dir = tempfile::tempdir().unwrap();
        let history_path = dir.path().join("hist.txt");
        let cfg = Configuration {
            color: false,
            edit_mode: EditMode::Vi,
            history: true,
            history_file: Some(history_path.clone()),
            history_limit: 100,
            history_ignore_dups: true,
            ..Default::default()
        };
        let shell = ShellBuilder::default().with_configuration(cfg).build();
        let mut conn = MockConnection::new();
        conn.expect_metadata()
            .with()
            .returning(|| Ok(Metadata::default()));
        let editor = shell
            .editor(&history_path.to_string_lossy(), &mut conn)
            .await
            .unwrap();
        drop(editor);

        // handle_readline_error with non-Interrupted error (color true and false)
        let color_shell = ShellBuilder::default()
            .with_configuration(Configuration {
                color: true,
                ..Default::default()
            })
            .build();
        assert_eq!(
            color_shell.handle_readline_error(&ReadlineError::Eof),
            LoopCondition::Exit(1)
        );
        let plain_shell = ShellBuilder::default()
            .with_configuration(Configuration {
                color: false,
                ..Default::default()
            })
            .build();
        assert_eq!(
            plain_shell.handle_readline_error(&ReadlineError::Eof),
            LoopCondition::Exit(1)
        );

        // evaluate error in agent_mode (prints JSON error) and non-agent color=false
        let mut agent_shell = ShellBuilder::default()
            .with_configuration(Configuration {
                agent_mode: true,
                bail_on_error: true,
                ..Default::default()
            })
            .with_command_manager(CommandManager::new())
            .build();
        let history = DefaultHistory::new();
        let mut conn = MockConnection::new();
        assert!(
            agent_shell
                .evaluate(&mut conn, &history, ".nonexistent".to_string())
                .await
                .is_err()
        );

        // invalid_command_help_available with color=false
        let mut no_color_shell = ShellBuilder::default()
            .with_configuration(Configuration {
                color: false,
                ..Default::default()
            })
            .build();
        assert!(
            no_color_shell
                .invalid_command_help_available("foo".to_string())
                .unwrap()
        );
    }

    #[tokio::test]
    async fn test_repl_execute_exit_and_bail_error() {
        let driver_id = "test-repl-exit-driver";
        let mut mock_driver = MockDriver::new();
        mock_driver.expect_identifier().returning(|| driver_id);
        mock_driver.expect_supports_file_type().returning(|_| false);
        mock_driver.expect_connect().returning(|_| {
            let mut c = MockConnection::new();
            c.expect_close().returning(|| Ok(()));
            Ok(Box::new(c))
        });
        DriverManager::add(Arc::new(mock_driver)).unwrap();

        let mut exit_shell = ShellBuilder::default()
            .with_configuration(Configuration {
                bail_on_error: true,
                ..Default::default()
            })
            .with_command_manager(CommandManager::default())
            .build();
        let exit_args = ShellArgs {
            url: format!("{driver_id}://"),
            commands: vec![".exit 7".to_string()],
            ..Default::default()
        };
        assert_eq!(exit_shell.execute(&exit_args).await.unwrap(), 7);

        let mut err_shell = ShellBuilder::default()
            .with_configuration(Configuration {
                bail_on_error: true,
                ..Default::default()
            })
            .with_command_manager(CommandManager::new())
            .build();
        let err_args = ShellArgs {
            url: format!("{driver_id}://"),
            commands: vec![".bad".to_string()],
            ..Default::default()
        };
        assert_eq!(err_shell.execute(&err_args).await.unwrap(), 1);

        // Execute commands from a file via ShellArgs::file
        let mut temp = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(&mut temp, b".exit 9\n").unwrap();
        let file_arg: clap_stdin::FileOrStdin<String> =
            temp.path().to_str().unwrap().parse().unwrap();
        let file_args = ShellArgs {
            url: format!("{driver_id}://"),
            file: Some(file_arg),
            ..Default::default()
        };
        assert_eq!(exit_shell.execute(&file_args).await.unwrap(), 9);
    }
}
