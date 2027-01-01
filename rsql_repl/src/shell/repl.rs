use crate::commands::{CommandManager, LoopCondition, ShellCommand, help};
use crate::executors;
use crate::executors::Executor;
use crate::shell::Result;
use crate::shell::ShellArgs;
use crate::shell::helper::ReplHelper;
use colored::Colorize;
use rsql_core::{Configuration, EditMode};
use rsql_drivers::{Connection, DriverManager, Metadata};
use rsql_formatters::writers::Output;
use rsql_formatters::{FormatterManager, Highlighter};
use rustyline::config::Configurer;
use rustyline::error::ReadlineError;
use rustyline::history::{DefaultHistory, FileHistory};
use rustyline::{ColorMode, CompletionType, Editor};
use std::fmt::Debug;
use std::sync::{Arc, RwLock};
use tokio::sync::Notify;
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
    /// Whether the most recent execution terminated due to a readline error (e.g. Ctrl-C or EOF).
    pub exited_on_readline_error: bool,
}

/// Shell implementation.
impl Shell {
    /// Execute the shell with the provided arguments.
    ///
    /// # Errors
    ///
    /// Returns an error if the shell fails to execute.
    pub async fn execute(&mut self, args: &ShellArgs) -> Result<i32> {
        self.exited_on_readline_error = false;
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

    fn editor(
        &self,
        history_file: &str,
        connection: &dyn Connection,
    ) -> Result<Editor<ReplHelper, FileHistory>> {
        let helper = ReplHelper::from_connection(&self.configuration, connection);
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
            check_history("load history", editor.load_history(history_file));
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
        let mut editor = self.editor(history_file.as_str(), connection)?;
        let mut snapshot = EditorConfigSnapshot::from_config(&self.configuration);
        let mut prefetch_initial_metadata = self.configuration.smart_completions;

        loop {
            let locale = self.configuration.locale.as_str();
            let prompt = t!(
                "prompt",
                locale = locale,
                program_name = self.configuration.program_name,
            );

            let readline = if std::mem::take(&mut prefetch_initial_metadata) {
                let metadata_handle = editor
                    .helper()
                    .map(|helper| helper.completer.metadata_handle());
                Self::prefetch_metadata_and_readline(metadata_handle, connection, || {
                    editor.readline(prompt.as_ref())
                })
                .await
            } else {
                let _progress_guard = rsql_core::suppress_progress();
                editor.readline(prompt.as_ref())
            };

            let loop_condition = match readline {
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
                        check_history(
                            "add history entry",
                            editor.add_history_entry(line.as_str()).map(drop),
                        );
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

    async fn prefetch_metadata_and_readline<F>(
        metadata_handle: Option<Arc<RwLock<Arc<Metadata>>>>,
        connection: &mut dyn Connection,
        read_line: F,
    ) -> std::result::Result<String, ReadlineError>
    where
        F: FnOnce() -> std::result::Result<String, ReadlineError>,
    {
        let Some(metadata_handle) = metadata_handle else {
            let _progress_guard = rsql_core::suppress_progress();
            return read_line();
        };

        if let Ok(rt_handle) = tokio::runtime::Handle::try_current()
            && rt_handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        {
            return tokio::task::block_in_place(|| {
                // Suppress indicatif progress bars for the entire scoped prefetch + readline
                // window so background driver spans cannot corrupt the interactive prompt.
                let progress_guard = rsql_core::suppress_progress();
                let cancel = Notify::new();
                let result = std::thread::scope(|scope| {
                    let handle = rt_handle.clone();
                    let cancel_ref = &cancel;
                    scope.spawn(move || {
                        let cancelled = handle.block_on(async {
                            tokio::select! {
                                biased;
                                () = cancel_ref.notified() => true,
                                result = connection.metadata() => {
                                    if let Ok(metadata) = result
                                        && let Ok(mut guard) = metadata_handle.write()
                                    {
                                        *guard = metadata;
                                    }
                                    false
                                }
                            }
                        });
                        if cancelled {
                            connection.mark_dirty();
                        }
                    });

                    let mut cancel_guard = CancelOnDrop {
                        notify: &cancel,
                        armed: true,
                    };
                    let result = read_line();
                    if result.is_ok() {
                        cancel_guard.armed = false;
                    }
                    drop(cancel_guard);
                    result
                });
                drop(progress_guard);
                result
            });
        }

        if let Ok(metadata) = connection.metadata().await
            && let Ok(mut guard) = metadata_handle.write()
        {
            *guard = metadata;
        }
        let _progress_guard = rsql_core::suppress_progress();
        read_line()
    }

    async fn sync_editor(
        &self,
        editor: &mut Editor<ReplHelper, FileHistory>,
        history_file: &str,
        connection: &mut dyn Connection,
        snapshot: &mut EditorConfigSnapshot,
    ) -> Result<()> {
        let metadata = if self.configuration.smart_completions {
            Some(connection.metadata().await?)
        } else {
            None
        };
        if let Some(helper) = editor.helper_mut() {
            if let Some(metadata) = metadata {
                helper.completer.set_metadata(metadata);
            }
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
    fn handle_readline_error(&mut self, error: &ReadlineError) -> LoopCondition {
        self.exited_on_readline_error = true;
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

fn check_history(action: &str, result: rustyline::Result<()>) {
    if let Err(error) = result {
        tracing::debug!("Failed to {action}: {error}");
    }
}

struct CancelOnDrop<'a> {
    notify: &'a Notify,
    armed: bool,
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.notify.notify_one();
        }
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
    use rsql_drivers::MockConnection;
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
        let mut shell = ShellBuilder::default().build();
        assert!(!shell.exited_on_readline_error);

        assert_eq!(
            shell.handle_readline_error(&ReadlineError::Interrupted),
            LoopCondition::Exit(0)
        );
        assert!(shell.exited_on_readline_error);
    }

    #[tokio::test]
    async fn test_execute() -> Result<()> {
        let configuration = Configuration {
            bail_on_error: false,
            ..Default::default()
        };
        let driver_identifier = crate::test_utils::register_test_driver()?;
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

    fn test_editor(color: bool) -> Result<()> {
        let configuration = Configuration {
            bail_on_error: false,
            color,
            history: false,
            ..Default::default()
        };
        let shell = ShellBuilder::default()
            .with_configuration(configuration)
            .build();
        let connection = MockConnection::new();
        let editor = shell.editor("history.txt", &connection)?;
        drop(editor);
        Ok(())
    }

    #[test]
    fn test_editor_color_true() -> Result<()> {
        test_editor(true)
    }

    #[test]
    fn test_editor_color_false() -> Result<()> {
        test_editor(false)
    }

    #[tokio::test]
    async fn test_evaluate() -> Result<()> {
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

    async fn test_eval_invalid_command(bail: bool, command_manager: CommandManager) -> Result<()> {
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
    async fn test_evaluate_invalid_command() -> Result<()> {
        test_eval_invalid_command(false, CommandManager::default()).await
    }

    #[tokio::test]
    async fn test_evaluate_invalid_command_help_not_available_no_bail() -> Result<()> {
        test_eval_invalid_command(false, CommandManager::new()).await
    }

    #[tokio::test]
    async fn test_evaluate_invalid_command_help_not_available_bail() -> Result<()> {
        test_eval_invalid_command(true, CommandManager::new()).await
    }

    #[test]
    fn test_invalid_command_help_available_returns_true() -> Result<()> {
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
    fn test_invalid_command_help_available_returns_false() -> Result<()> {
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
        let conn = MockConnection::new();
        let editor = shell
            .editor(&history_path.to_string_lossy(), &conn)
            .unwrap();
        drop(editor);

        // handle_readline_error with non-Interrupted error (color true and false)
        let mut color_shell = ShellBuilder::default()
            .with_configuration(Configuration {
                color: true,
                ..Default::default()
            })
            .build();
        assert_eq!(
            color_shell.handle_readline_error(&ReadlineError::Eof),
            LoopCondition::Exit(1)
        );
        assert!(color_shell.exited_on_readline_error);
        let mut plain_shell = ShellBuilder::default()
            .with_configuration(Configuration {
                color: false,
                ..Default::default()
            })
            .build();
        assert_eq!(
            plain_shell.handle_readline_error(&ReadlineError::Eof),
            LoopCondition::Exit(1)
        );
        assert!(plain_shell.exited_on_readline_error);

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
    async fn test_sync_editor_color_keymap_and_history() -> Result<()> {
        let cfg = Configuration {
            color: false,
            history: false,
            smart_completions: false,
            edit_mode: EditMode::Emacs,
            ..Default::default()
        };
        let mut shell = ShellBuilder::default().with_configuration(cfg).build();
        let mut conn = MockConnection::new();
        let mut editor = shell.editor("", &conn)?;
        let mut snapshot = EditorConfigSnapshot::from_config(&shell.configuration);
        shell.configuration.color = true;
        shell.configuration.edit_mode = EditMode::Vi;
        shell.configuration.history = true;
        shell.configuration.history_limit = 2;
        shell
            .sync_editor(&mut editor, "", &mut conn, &mut snapshot)
            .await?;
        assert!(snapshot.color);
        assert_eq!(snapshot.edit_mode, EditMode::Vi);
        assert!(snapshot.history);
        assert_eq!(snapshot.history_limit, 2);

        shell.configuration.color = false;
        shell.configuration.edit_mode = EditMode::Emacs;
        shell.configuration.history_ignore_dups = !snapshot.history_ignore_dups;
        shell.configuration.history_limit = 1;
        shell
            .sync_editor(&mut editor, "", &mut conn, &mut snapshot)
            .await?;
        assert!(!snapshot.color);
        assert_eq!(snapshot.edit_mode, EditMode::Emacs);
        assert_eq!(
            snapshot.history_ignore_dups,
            shell.configuration.history_ignore_dups
        );
        assert_eq!(snapshot.history_limit, 1);
        assert!(editor.add_history_entry("SELECT 1;")?);
        assert!(editor.add_history_entry("SELECT 2;")?);
        assert_eq!(rustyline::history::History::len(editor.history()), 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_sync_editor_metadata_when_smart_completions_toggled() -> Result<()> {
        let cfg = Configuration {
            color: false,
            history: false,
            smart_completions: false,
            ..Default::default()
        };
        let mut shell = ShellBuilder::default().with_configuration(cfg).build();
        let mut conn = MockConnection::new();
        let mut editor = shell.editor("history.txt", &conn)?;
        let mut snapshot = EditorConfigSnapshot::from_config(&shell.configuration);
        shell
            .sync_editor(&mut editor, "history.txt", &mut conn, &mut snapshot)
            .await?;

        shell.configuration.smart_completions = true;
        let mut enabled_conn = MockConnection::new();
        enabled_conn.expect_metadata().returning(|| {
            let mut metadata = Metadata::default();
            metadata.add(rsql_drivers::Catalog::new("synced", true));
            Ok(metadata)
        });
        shell
            .sync_editor(&mut editor, "history.txt", &mut enabled_conn, &mut snapshot)
            .await?;
        let handle = editor.helper().expect("helper").completer.metadata_handle();
        assert_eq!(
            handle
                .read()
                .unwrap()
                .current_catalog()
                .map(rsql_drivers::Catalog::name),
            Some("synced")
        );
        Ok(())
    }

    static PREFETCH_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn test_prefetch_metadata_and_readline_current_thread() {
        let _lock = PREFETCH_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let mut conn = MockConnection::new();
            let line = Shell::prefetch_metadata_and_readline(None, &mut conn, || {
                assert!(rsql_core::is_progress_suppressed());
                Ok("SELECT 1".to_string())
            })
            .await
            .unwrap();
            assert_eq!(line, "SELECT 1");
            assert!(!rsql_core::is_progress_suppressed());

            let handle = Arc::new(RwLock::new(Arc::new(Metadata::default())));
            let mut ok_conn = MockConnection::new();
            ok_conn.expect_metadata().returning(|| {
                let mut metadata = Metadata::default();
                metadata.add(rsql_drivers::Catalog::new("current_thread", true));
                Ok(metadata)
            });
            let line = Shell::prefetch_metadata_and_readline(
                Some(Arc::clone(&handle)),
                &mut ok_conn,
                || {
                    assert!(rsql_core::is_progress_suppressed());
                    Ok("SELECT 2".to_string())
                },
            )
            .await
            .unwrap();
            assert_eq!(line, "SELECT 2");
            assert!(!rsql_core::is_progress_suppressed());
            assert_eq!(
                handle
                    .read()
                    .unwrap()
                    .current_catalog()
                    .map(rsql_drivers::Catalog::name),
                Some("current_thread")
            );

            let mut err_conn = MockConnection::new();
            err_conn
                .expect_metadata()
                .returning(|| Err(rsql_drivers::Error::connection("metadata failed")));
            let line = Shell::prefetch_metadata_and_readline(
                Some(Arc::clone(&handle)),
                &mut err_conn,
                || Ok("SELECT 4".to_string()),
            )
            .await
            .unwrap();
            assert_eq!(line, "SELECT 4");
        });
    }

    #[test]
    fn test_prefetch_metadata_and_readline_multi_thread() {
        let _lock = PREFETCH_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let handle = Arc::new(RwLock::new(Arc::new(Metadata::default())));
            let mut conn = MockConnection::new();
            conn.expect_metadata().returning(|| {
                let mut metadata = Metadata::default();
                metadata.add(rsql_drivers::Catalog::new("multi_thread", true));
                Ok(metadata)
            });
            let line =
                Shell::prefetch_metadata_and_readline(Some(Arc::clone(&handle)), &mut conn, || {
                    Ok("SELECT 3".to_string())
                })
                .await
                .unwrap();
            assert_eq!(line, "SELECT 3");
            assert_eq!(
                handle
                    .read()
                    .unwrap()
                    .current_catalog()
                    .map(rsql_drivers::Catalog::name),
                Some("multi_thread")
            );

            let mut err_conn = MockConnection::new();
            err_conn
                .expect_metadata()
                .returning(|| Err(rsql_drivers::Error::connection("metadata failed")));
            let line = Shell::prefetch_metadata_and_readline(
                Some(Arc::clone(&handle)),
                &mut err_conn,
                || Ok("SELECT 5".to_string()),
            )
            .await
            .unwrap();
            assert_eq!(line, "SELECT 5");
        });
    }

    #[tokio::test]
    async fn test_repl_execute_exit_and_bail_error() {
        let driver_id = crate::test_utils::register_test_driver().unwrap();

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

    #[derive(Debug)]
    enum MetadataBehavior {
        Delay(std::time::Duration, Arc<Metadata>),
        HangUntilCancelled(std::sync::mpsc::SyncSender<()>),
        RecordProgressSuppression {
            metadata_suppressed: Arc<std::sync::atomic::AtomicBool>,
            spawned_task_suppressed: Arc<std::sync::atomic::AtomicBool>,
            metadata: Arc<Metadata>,
        },
    }

    #[derive(Debug)]
    struct TestPrefetchConnection {
        behavior: Option<MetadataBehavior>,
        dirty: bool,
    }

    impl Connection for TestPrefetchConnection {
        fn url(&self) -> &'static str {
            "test-prefetch://"
        }

        fn execute_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [rsql_drivers::ValueRef<'p>],
        ) -> rsql_drivers::BoxFuture<'p, rsql_drivers::Result<u64>>
        where
            'c: 'p,
        {
            Box::pin(async { Ok(0) })
        }

        fn query_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [rsql_drivers::ValueRef<'p>],
        ) -> rsql_drivers::BoxFuture<'p, rsql_drivers::Result<rsql_drivers::BoxQueryResult<'c>>>
        where
            'c: 'p,
        {
            Box::pin(async {
                Ok(
                    Box::pin(rsql_drivers::MemoryQueryResult::new(Vec::new(), Vec::new()))
                        as rsql_drivers::BoxQueryResult<'c>,
                )
            })
        }

        fn is_dirty(&self) -> bool {
            self.dirty
        }

        fn mark_dirty(&mut self) {
            self.dirty = true;
        }

        fn metadata(&mut self) -> rsql_drivers::BoxFuture<'_, rsql_drivers::Result<Arc<Metadata>>> {
            let behavior = self.behavior.take();
            Box::pin(async move {
                match behavior {
                    Some(MetadataBehavior::Delay(duration, metadata)) => {
                        tokio::time::sleep(duration).await;
                        Ok(metadata)
                    }
                    Some(MetadataBehavior::HangUntilCancelled(started_tx)) => {
                        started_tx.send(()).expect("test receiver must be alive");
                        std::future::pending::<rsql_drivers::Result<Arc<Metadata>>>().await
                    }
                    Some(MetadataBehavior::RecordProgressSuppression {
                        metadata_suppressed,
                        spawned_task_suppressed,
                        metadata,
                    }) => {
                        metadata_suppressed.store(
                            rsql_core::is_progress_suppressed(),
                            std::sync::atomic::Ordering::Release,
                        );
                        let inner_flag = Arc::clone(&spawned_task_suppressed);
                        tokio::spawn(async move {
                            inner_flag.store(
                                rsql_core::is_progress_suppressed(),
                                std::sync::atomic::Ordering::Release,
                            );
                        })
                        .await
                        .expect("spawned driver subtask must not panic");
                        Ok(metadata)
                    }
                    None => Ok(Arc::new(Metadata::new())),
                }
            })
        }
    }

    fn sample_metadata_with_users() -> Arc<Metadata> {
        let mut metadata = Metadata::new();
        let mut catalog = rsql_drivers::Catalog::new("main", true);
        let mut schema = rsql_drivers::Schema::new("public", true);
        schema.add(rsql_drivers::Table::new("users"));
        catalog.add(schema);
        metadata.add(catalog);
        Arc::new(metadata)
    }

    #[tokio::test]
    async fn test_prefetch_connection_defaults() {
        use rsql_drivers::QueryResultExt;

        let mut conn = TestPrefetchConnection {
            behavior: None,
            dirty: false,
        };
        assert_eq!(conn.url(), "test-prefetch://");
        assert_eq!(conn.execute_refs("SELECT 1", &[]).await.unwrap(), 0);
        let result = conn.query_refs("SELECT 1", &[]).await.unwrap();
        assert_eq!(result.columns(), []);
        drop(result);
        let metadata = conn.metadata().await.unwrap();
        assert_eq!(metadata.catalogs().len(), 0);
    }

    #[test]
    fn test_prefetch_metadata_and_readline_completes_cleanly_on_single_worker() {
        let _lock = PREFETCH_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            // Run inside `tokio::spawn` on a 1-worker-thread runtime to ensure `block_in_place`
            // hands off the worker so the concurrent `metadata()` future never deadlocks.
            let handle = tokio::spawn(async {
                let metadata_handle = Arc::new(RwLock::new(Arc::new(Metadata::new())));
                let mut conn = TestPrefetchConnection {
                    behavior: Some(MetadataBehavior::Delay(
                        std::time::Duration::from_millis(30),
                        sample_metadata_with_users(),
                    )),
                    dirty: false,
                };

                let line = Shell::prefetch_metadata_and_readline(
                    Some(Arc::clone(&metadata_handle)),
                    &mut conn,
                    || Ok("SELECT 1".to_string()),
                )
                .await
                .unwrap();

                assert_eq!(line, "SELECT 1");
                assert!(!conn.is_dirty());
                let has_users = metadata_handle
                    .read()
                    .unwrap()
                    .current_catalog_schema()
                    .and_then(|schema| schema.get("users"))
                    .is_some();
                assert!(has_users);
            });

            tokio::time::timeout(std::time::Duration::from_secs(5), handle)
                .await
                .expect("prefetch must not deadlock on a 1-worker runtime")
                .unwrap();
        });
    }

    #[test]
    fn test_prefetch_metadata_and_readline_cancels_promptly_on_interrupted_and_eof() {
        let _lock = PREFETCH_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            for make_error in [|| ReadlineError::Interrupted, || ReadlineError::Eof] {
                let handle = tokio::spawn(async move {
                    let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
                    let metadata_handle = Arc::new(RwLock::new(Arc::new(Metadata::new())));
                    let mut conn = TestPrefetchConnection {
                        behavior: Some(MetadataBehavior::HangUntilCancelled(started_tx)),
                        dirty: false,
                    };

                    let result = Shell::prefetch_metadata_and_readline(
                        Some(Arc::clone(&metadata_handle)),
                        &mut conn,
                        move || {
                            started_rx
                                .recv_timeout(std::time::Duration::from_secs(2))
                                .expect("metadata query should start while readline is active");
                            Err(make_error())
                        },
                    )
                    .await;

                    assert!(result.is_err());
                    assert!(conn.is_dirty());
                    let has_schema = metadata_handle
                        .read()
                        .unwrap()
                        .current_catalog_schema()
                        .is_some();
                    assert!(!has_schema);
                });

                tokio::time::timeout(std::time::Duration::from_secs(2), handle)
                    .await
                    .expect("Ctrl-C / Ctrl-D must cancel in-flight metadata promptly")
                    .unwrap();
            }
        });
    }

    #[test]
    fn test_prefetch_metadata_and_readline_suppresses_progress_bars() {
        let _lock = PREFETCH_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!rsql_core::is_progress_suppressed());

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        runtime.block_on(async {
            let metadata_suppressed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let spawned_task_suppressed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let metadata_handle = Arc::new(RwLock::new(Arc::new(Metadata::new())));
            let mut conn = TestPrefetchConnection {
                behavior: Some(MetadataBehavior::RecordProgressSuppression {
                    metadata_suppressed: Arc::clone(&metadata_suppressed),
                    spawned_task_suppressed: Arc::clone(&spawned_task_suppressed),
                    metadata: sample_metadata_with_users(),
                }),
                dirty: false,
            };

            let line = Shell::prefetch_metadata_and_readline(
                Some(Arc::clone(&metadata_handle)),
                &mut conn,
                || {
                    assert!(rsql_core::is_progress_suppressed());
                    Ok("SELECT 1".to_string())
                },
            )
            .await
            .unwrap();

            assert_eq!(line, "SELECT 1");
            assert!(metadata_suppressed.load(std::sync::atomic::Ordering::Acquire));
            assert!(spawned_task_suppressed.load(std::sync::atomic::Ordering::Acquire));
        });

        assert!(!rsql_core::is_progress_suppressed());
    }

    #[tokio::test]
    async fn load_existing_history_without_a_limit() -> Result<()> {
        use rustyline::history::History as _;
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("history");
        std::fs::write(&file, "SELECT 1;\n")?;
        let path = file.to_string_lossy();
        let mut shell = ShellBuilder::default()
            .with_configuration(Configuration {
                history: true,
                history_limit: 0,
                smart_completions: false,
                ..Default::default()
            })
            .build();
        let mut conn = MockConnection::new();
        let editor = shell.editor(&path, &conn)?;
        assert_eq!(editor.history().len(), 1);
        shell.configuration.history = false;
        let mut snapshot = EditorConfigSnapshot::from_config(&shell.configuration);
        let mut editor = shell.editor(&path, &conn)?;
        editor.set_helper(None);
        shell.configuration.history = true;
        shell
            .sync_editor(&mut editor, &path, &mut conn, &mut snapshot)
            .await?;
        assert_eq!(editor.history().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn invalid_commands_with_and_without_help() -> Result<()> {
        for color in [true, false] {
            let mut shell = ShellBuilder::default()
                .with_configuration(Configuration {
                    locale: "en".to_string(),
                    color,
                    agent_mode: false,
                    bail_on_error: true,
                    ..Default::default()
                })
                .build();
            let mut conn = MockConnection::new();
            let history = DefaultHistory::new();
            let invalid = ".invalid_command".to_string();
            let action = shell.evaluate(&mut conn, &history, invalid.clone()).await?;
            assert_eq!(action, LoopCondition::Continue);
            assert!(shell.output.to_string().contains(".help"));
            shell.output.set(Box::new(crate::ClosedOutput));
            assert!(
                shell
                    .evaluate(&mut conn, &history, invalid.clone())
                    .await
                    .is_err()
            );
            shell.command_manager = CommandManager::new();
            assert!(shell.evaluate(&mut conn, &history, invalid).await.is_err());
        }
        Ok(())
    }
}
