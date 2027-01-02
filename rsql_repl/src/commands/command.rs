use crate::commands::Error::InvalidOption;
use crate::commands::error::Result;
use async_trait::async_trait;
use rsql_core::Configuration;
use rsql_drivers::{BoxQueryResult, Connection, ConnectionExt};
use rsql_formatters::writers::Output;
use rsql_formatters::{Formatter, FormatterManager};
use rustyline::history::DefaultHistory;
use std::fmt::Debug;
use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MAX_READ_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Validates a file path supplied to REPL commands (`.read`, `.output`, `.tee`) against embedded
/// NUL bytes, Windows UNC/device namespaces, reserved DOS device names, and (for writes) symlinks
/// or non-regular files.
pub(crate) fn validate_command_file_path(raw: &str, for_write: bool) -> Result<PathBuf> {
    if raw.is_empty() {
        return Err(crate::commands::Error::IoError(
            "File path cannot be empty".to_string(),
        ));
    }
    if raw.contains('\0') {
        return Err(crate::commands::Error::IoError(
            "File path cannot contain NUL bytes".to_string(),
        ));
    }

    #[cfg(target_os = "windows")]
    {
        if raw.starts_with("//")
            || raw.starts_with("\\\\")
            || raw.starts_with("/\\")
            || raw.starts_with("\\/")
        {
            return Err(crate::commands::Error::IoError(
                "UNC and device-namespace paths are not allowed".to_string(),
            ));
        }
    }

    let path = PathBuf::from(raw);

    #[cfg(target_os = "windows")]
    {
        use std::path::{Component, Prefix};
        for component in path.components() {
            match component {
                Component::Prefix(prefix) if !matches!(prefix.kind(), Prefix::Disk(_)) => {
                    return Err(crate::commands::Error::IoError(
                        "UNC and device-namespace paths are not allowed".to_string(),
                    ));
                }
                Component::Normal(part) => {
                    let part_str = part.to_string_lossy();
                    if rsql_driver::is_windows_reserved_device_name(&part_str) {
                        return Err(crate::commands::Error::IoError(format!(
                            "Reserved Windows device name '{part_str}' is not allowed in file paths"
                        )));
                    }
                }
                _ => {}
            }
        }
    }

    if for_write && let Ok(meta) = std::fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() {
            return Err(crate::commands::Error::IoError(format!(
                "Refusing to write to symlink '{}'",
                path.display()
            )));
        }
        if !meta.is_file() {
            return Err(crate::commands::Error::IoError(format!(
                "Refusing to write to non-regular file '{}'",
                path.display()
            )));
        }
    }

    Ok(path)
}

fn create_safe_output_file_sync(path: &Path) -> std::io::Result<File> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Refusing to write to symlink '{}'", path.display()),
            ));
        }
        if !meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Refusing to write to non-regular file '{}'", path.display()),
            ));
        }
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Refusing to write to non-regular file '{}'", path.display()),
        ));
    }
    Ok(file)
}

/// Validates and creates an output file off the async runtime.
pub(crate) async fn create_command_output_file(raw: &str) -> Result<File> {
    let path = validate_command_file_path(raw, true)?;
    #[cfg(not(target_family = "wasm"))]
    let file = tokio::task::spawn_blocking(move || create_safe_output_file_sync(&path))
        .await
        .map_err(|error| crate::commands::Error::IoError(error.to_string()))??;
    #[cfg(target_family = "wasm")]
    let file = create_safe_output_file_sync(&path)?;
    Ok(file)
}

fn read_bounded_regular_file_sync(path: &Path) -> std::io::Result<String> {
    let pre_meta = std::fs::symlink_metadata(path)?;
    if pre_meta.file_type().is_symlink() {
        let target_meta = std::fs::metadata(path)?;
        if !target_meta.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("Refusing to read non-regular file '{}'", path.display()),
            ));
        }
    } else if !pre_meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Refusing to read non-regular file '{}'", path.display()),
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("Refusing to read non-regular file '{}'", path.display()),
        ));
    }
    if meta.len() > MAX_READ_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "File '{}' exceeds maximum size of {MAX_READ_FILE_BYTES} bytes",
                path.display()
            ),
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_READ_FILE_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_READ_FILE_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "File '{}' exceeds maximum size of {MAX_READ_FILE_BYTES} bytes",
                path.display()
            ),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Validates and reads a regular UTF-8 SQL script file up to `MAX_READ_FILE_BYTES` off the async
/// runtime.
pub(crate) async fn read_command_file_bounded(raw: &str) -> Result<String> {
    let path = validate_command_file_path(raw, false)?;
    #[cfg(not(target_family = "wasm"))]
    let contents = tokio::task::spawn_blocking(move || read_bounded_regular_file_sync(&path))
        .await
        .map_err(|error| crate::commands::Error::IoError(error.to_string()))??;
    #[cfg(target_family = "wasm")]
    let contents = read_bounded_regular_file_sync(&path)?;
    Ok(contents)
}

/// Looks up a formatter by name, returning [`rsql_formatters::Error::UnknownFormat`] if missing.
pub(crate) fn get_formatter<'a>(
    formatter_manager: &'a FormatterManager,
    format: &str,
) -> Result<&'a dyn Formatter> {
    formatter_manager.get(format).ok_or_else(|| {
        rsql_formatters::Error::UnknownFormat {
            format: format.to_string(),
        }
        .into()
    })
}

/// Executes a query and processes its result stream under an optional timeout, marking
/// `connection` dirty whenever the timeout elapses.
#[cfg(test)]
pub(crate) async fn run_query_with_timeout<T, F>(
    connection: &mut dyn Connection,
    sql: &str,
    timeout: Option<Duration>,
    label: &str,
    consume: F,
) -> Result<T>
where
    F: AsyncFnOnce(BoxQueryResult<'_>) -> Result<T>,
{
    let active_timeout = timeout.filter(|duration| !duration.is_zero());
    let deadline =
        active_timeout.and_then(|duration| tokio::time::Instant::now().checked_add(duration));
    run_query_with_deadline(connection, sql, active_timeout, deadline, label, consume).await
}

/// Executes a query and processes its result stream bounded by an explicit deadline, returning
/// [`crate::commands::Error::QueryTimeout`] and marking `connection` dirty if the deadline elapses.
pub(crate) async fn run_query_with_deadline<T, F>(
    connection: &mut dyn Connection,
    sql: &str,
    timeout: Option<Duration>,
    deadline: Option<tokio::time::Instant>,
    label: &str,
    consume: F,
) -> Result<T>
where
    F: AsyncFnOnce(BoxQueryResult<'_>) -> Result<T>,
{
    let outcome: Result<T> = async {
        let query_result = match (timeout, deadline) {
            (Some(duration), Some(deadline)) if !duration.is_zero() => {
                tokio::time::timeout_at(deadline, connection.query(sql, ()))
                    .await
                    .map_err(|_elapsed| crate::commands::Error::QueryTimeout {
                        label: label.to_string(),
                        timeout: duration,
                    })??
            }
            _ => connection.query(sql, ()).await?,
        };
        match (timeout, deadline) {
            (Some(duration), Some(deadline)) if !duration.is_zero() => {
                tokio::time::timeout_at(deadline, consume(query_result))
                    .await
                    .map_err(|_elapsed| crate::commands::Error::QueryTimeout {
                        label: label.to_string(),
                        timeout: duration,
                    })?
            }
            _ => consume(query_result).await,
        }
    }
    .await;
    if matches!(outcome, Err(crate::commands::Error::QueryTimeout { .. })) {
        connection.mark_dirty();
    }
    outcome
}

/// Loop condition for commands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LoopCondition {
    /// Continue executing the REPL loop.
    Continue,
    /// Exit the REPL loop with the specified exit code.
    Exit(i32),
}

/// Options for commands.
pub struct CommandOptions<'a> {
    /// Mutable application configuration.
    pub configuration: &'a mut Configuration,
    /// Registry of available REPL commands.
    pub command_manager: &'a CommandManager,
    /// Registry of available result formatters.
    pub formatter_manager: &'a FormatterManager,
    /// Command history from the interactive editor.
    pub history: &'a DefaultHistory,
    /// Active database connection.
    pub connection: &'a mut dyn Connection,
    /// Tokenized command name and arguments.
    pub input: Vec<String>,
    /// Output destination for command output.
    pub output: &'a mut Output,
}

impl Debug for CommandOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommandOptions")
            .field("configuration", &self.configuration)
            .field("command_manager", &self.command_manager)
            .field("formatter_manager", &self.formatter_manager)
            .field("connection", &self.connection)
            .field("output", &self.output)
            .field("input", &self.input)
            .finish()
    }
}

/// Trait that defines a command
#[async_trait]
pub trait ShellCommand: Debug + Sync {
    /// Get the name of the command
    fn name(&self, locale: &str) -> String;
    /// Get the arguments for the command
    fn args(&self, _locale: &str) -> String {
        String::new()
    }
    /// Get the description of the command
    fn description(&self, locale: &str) -> String;
    /// Execute the command.
    ///
    /// # Errors
    ///
    /// Returns an error if arguments are invalid or command execution fails.
    async fn execute<'a>(&self, options: CommandOptions<'a>) -> Result<LoopCondition>;
}

/// Convenience trait for commands that toggle a boolean configuration flag with `on`/`off`.
#[async_trait]
pub trait ToggleShellCommand: Debug + Sync {
    /// Reads the current boolean value of the setting from `options`.
    fn get_value(&self, options: &CommandOptions<'_>) -> bool;
    /// Updates the boolean value of the setting in `options`.
    fn set_value(&self, options: &mut CommandOptions<'_>, value: bool);

    /// Returns the localization key for the command name.
    fn get_name(&self) -> &'static str;
    /// Returns the localization key for the command description.
    fn get_description(&self) -> &'static str;
    /// Returns the localization key for displaying the current setting state.
    fn get_setting_str(&self) -> &'static str;
}

#[async_trait]
impl<T: ToggleShellCommand> ShellCommand for T {
    fn name(&self, locale: &str) -> String {
        t!(self.get_name(), locale = locale).to_string()
    }
    fn args(&self, locale: &str) -> String {
        let on = t!("on", locale = locale).to_string();
        let off = t!("off", locale = locale).to_string();
        t!("on_off_argument", locale = locale, on = on, off = off).to_string()
    }
    fn description(&self, locale: &str) -> String {
        t!(self.get_description(), locale = locale).to_string()
    }
    async fn execute<'a>(&self, mut options: CommandOptions<'a>) -> Result<LoopCondition> {
        let locale = options.configuration.locale.as_str();
        let on = t!("on", locale = locale).to_string();
        let off = t!("off", locale = locale).to_string();

        if options.input.len() <= 1 {
            let setting_enabled_text = if self.get_value(&options) { on } else { off };
            let setting = t!(
                self.get_setting_str(),
                locale = locale,
                setting = setting_enabled_text
            )
            .to_string();
            writeln!(options.output, "{setting}")?;
            return Ok(LoopCondition::Continue);
        }

        let argument = options
            .input
            .get(1)
            .map_or_else(String::new, |argument| argument.to_lowercase());
        let new_setting = if argument == on {
            true
        } else if argument == off {
            false
        } else {
            return Err(InvalidOption {
                command_name: self.name(locale),
                option: argument,
            });
        };

        self.set_value(&mut options, new_setting);

        Ok(LoopCondition::Continue)
    }
}

/// Manages the active commands.
#[derive(Debug)]
pub struct CommandManager {
    commands: Vec<Box<dyn ShellCommand>>,
}

impl CommandManager {
    /// Create a new instance of the `CommandManager` struct.
    #[must_use]
    pub fn new() -> Self {
        Self {
            commands: Vec::new(),
        }
    }

    /// Add a new command to the list of available commands.
    pub fn add(&mut self, command: Box<dyn ShellCommand>) {
        let () = &self.commands.push(command);
    }

    /// Get a command by name.
    #[must_use]
    pub fn get(&self, locale: &str, name: &str) -> Option<&dyn ShellCommand> {
        for command in &self.commands {
            if command.name(locale) == name {
                return Some(command.as_ref());
            }
        }
        None
    }

    /// Gets a command by exact name or unique prefix.
    #[must_use]
    pub fn get_starts_with(&self, locale: &str, prefix: &str) -> Option<&dyn ShellCommand> {
        if let Some(exact) = self.get(locale, prefix) {
            return Some(exact);
        }

        let mut result: Option<&dyn ShellCommand> = None;
        for command in &self.commands {
            if command.name(locale).starts_with(prefix) {
                if result.is_some() {
                    return None;
                }
                result = Some(command.as_ref());
            }
        }

        result
    }

    /// Get an iterator over the available commands.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &dyn ShellCommand> {
        self.commands.iter().map(AsRef::as_ref)
    }
}

/// Default implementation for the `CommandManager` struct.
impl Default for CommandManager {
    fn default() -> Self {
        let mut commands = Self::new();

        commands.add(Box::new(crate::commands::bail::Command));
        commands.add(Box::new(crate::commands::catalogs::Command));
        commands.add(Box::new(crate::commands::changes::Command));
        commands.add(Box::new(crate::commands::clear::Command));
        commands.add(Box::new(crate::commands::color::Command));
        commands.add(Box::new(crate::commands::completions::Command));
        commands.add(Box::new(crate::commands::describe::Command));
        commands.add(Box::new(crate::commands::drivers::Command));
        commands.add(Box::new(crate::commands::echo::Command));
        commands.add(Box::new(crate::commands::exit::Command));
        commands.add(Box::new(crate::commands::footer::Command));
        commands.add(Box::new(crate::commands::foreign::Command));
        commands.add(Box::new(crate::commands::format::Command));
        commands.add(Box::new(crate::commands::header::Command));
        commands.add(Box::new(crate::commands::help::Command));
        commands.add(Box::new(crate::commands::history::Command));
        commands.add(Box::new(crate::commands::indexes::Command));
        commands.add(Box::new(crate::commands::limit::Command));
        commands.add(Box::new(crate::commands::locale::Command));
        commands.add(Box::new(crate::commands::output::Command));
        commands.add(Box::new(crate::commands::primary::Command));
        commands.add(Box::new(crate::commands::print::Command));
        commands.add(Box::new(crate::commands::profile::Command));
        commands.add(Box::new(crate::commands::quit::Command));
        commands.add(Box::new(crate::commands::read::Command));
        commands.add(Box::new(crate::commands::rows::Command));
        commands.add(Box::new(crate::commands::sample::Command));
        commands.add(Box::new(crate::commands::schema::Command));
        commands.add(Box::new(crate::commands::schemas::Command));
        commands.add(Box::new(crate::commands::sleep::Command));
        commands.add(Box::new(crate::commands::system::Command));
        commands.add(Box::new(crate::commands::tables::Command));
        commands.add(Box::new(crate::commands::tee::Command));
        commands.add(Box::new(crate::commands::timer::Command));
        commands.add(Box::new(crate::commands::views::Command));

        commands
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_drivers::MockConnection;
    use rustyline::history::FileHistory;
    use std::collections::HashMap;

    #[test]
    fn test_debug() {
        let options = CommandOptions {
            configuration: &mut Configuration::default(),
            command_manager: &CommandManager::default(),
            formatter_manager: &FormatterManager::default(),
            connection: &mut MockConnection::new(),
            history: &FileHistory::default(),
            input: vec!["42".to_string()],
            output: &mut Output::default(),
        };

        let debug = format!("{options:?}");
        assert!(debug.contains("CommandOptions"));
        assert!(debug.contains("configuration"));
        assert!(debug.contains("command_manager"));
        assert!(debug.contains("formatter_manager"));
        assert!(debug.contains("connection"));
        assert!(debug.contains("input"));
        assert!(debug.contains("42"));
    }

    #[test]
    fn test_commands() {
        let command = crate::commands::help::Command;
        let locale = "en";
        let command_name = command.name(locale);
        let mut command_manager = CommandManager::new();
        assert_eq!(command_manager.commands.len(), 0);

        command_manager.add(Box::new(command));

        assert_eq!(command_manager.commands.len(), 1);
        let result = command_manager.get(locale, command_name.as_str());
        assert!(result.is_some());

        let mut command_count = 0;
        command_manager.iter().for_each(|_command| {
            command_count += 1;
        });
        assert_eq!(command_count, 1);
    }

    #[test]
    fn test_get_starts_with() {
        let command_manager = CommandManager::default();
        let locale = "en";
        let header_command = command_manager.get(locale, "header");
        let help_command = command_manager.get(locale, "help");

        assert!(header_command.is_some());
        assert!(help_command.is_some());

        let result = command_manager.get_starts_with(locale, "he");
        assert!(result.is_none());

        let result = command_manager.get_starts_with(locale, "head");
        assert!(result.is_some());

        // Exact matches win over longer commands sharing the same prefix (schema vs schemas)
        let exact_schema = command_manager.get_starts_with(locale, "schema");
        assert_eq!(
            exact_schema.map(|cmd| cmd.name(locale)),
            Some("schema".to_string())
        );
        let exact_schemas = command_manager.get_starts_with(locale, "schemas");
        assert_eq!(
            exact_schemas.map(|cmd| cmd.name(locale)),
            Some("schemas".to_string())
        );
        assert!(command_manager.get_starts_with(locale, "schem").is_none());
    }

    #[test]
    fn test_command_manager_default() {
        let command_manager = CommandManager::default();
        assert_eq!(command_manager.commands.len(), 35);
    }

    #[test]
    fn test_commands_unique_for_each_locale() {
        let command_manager = CommandManager::default();
        let locales = available_locales!();

        for locale in &locales {
            let mut names = HashMap::new();
            for command in command_manager.iter() {
                let name = command.name(locale);
                assert!(
                    !name.contains(' '),
                    "Command name \"{name}\" in locale \"{locale}\" contains a space"
                );
                assert!(
                    names.insert(name.clone(), command).is_none(),
                    "Duplicate command name \"{name}\" in locale \"{locale}\""
                );
            }
        }
    }

    #[test]
    fn test_get_formatter_found_and_unknown() {
        let manager = FormatterManager::default();
        #[cfg(feature = "format-psql")]
        assert!(get_formatter(&manager, "psql").is_ok());

        let err = get_formatter(&manager, "no_such_format").expect_err("expected unknown format");
        assert!(err.to_string().contains("no_such_format"));
    }

    #[tokio::test]
    async fn test_query_with_timeout_success_and_elapsed() -> Result<()> {
        #[derive(Debug)]
        struct PendingConnection {
            url: String,
            dirty: bool,
        }

        impl Connection for PendingConnection {
            fn url(&self) -> &str {
                &self.url
            }

            fn is_dirty(&self) -> bool {
                self.dirty
            }

            fn mark_dirty(&mut self) {
                self.dirty = true;
            }

            fn execute_refs<'c, 'p>(
                &'c mut self,
                _sql: &'p str,
                _params: &'p [rsql_drivers::ValueRef<'p>],
            ) -> rsql_drivers::BoxFuture<'p, rsql_drivers::Result<u64>>
            where
                'c: 'p,
            {
                Box::pin(std::future::pending())
            }

            fn query_refs<'c, 'p>(
                &'c mut self,
                _sql: &'p str,
                _params: &'p [rsql_drivers::ValueRef<'p>],
            ) -> rsql_drivers::BoxFuture<'p, rsql_drivers::Result<BoxQueryResult<'c>>>
            where
                'c: 'p,
            {
                Box::pin(std::future::pending())
            }
        }
        let mut mock = MockConnection::new();
        mock.expect_query()
            .returning(|_, _| Ok(Box::pin(rsql_drivers::MemoryQueryResult::default())));
        run_query_with_timeout(&mut mock, "SELECT 1", None, "Sample", async |_| Ok(())).await?;
        run_query_with_timeout(
            &mut mock,
            "SELECT 1",
            Some(Duration::from_secs(1)),
            "Sample",
            async |_| Ok(()),
        )
        .await?;

        let mut pending = PendingConnection {
            url: "pending://".to_string(),
            dirty: false,
        };
        assert_eq!(pending.url(), "pending://");
        drop(pending.execute_refs("SELECT 1", &[]));
        let err = run_query_with_timeout(
            &mut pending,
            "SELECT 1",
            Some(Duration::from_millis(1)),
            "Profile",
            async |_| Ok(()),
        )
        .await
        .expect_err("expected query timeout");
        assert!(err.to_string().contains("Profile query timed out after"));
        assert!(pending.is_dirty());
        Ok(())
    }
}
