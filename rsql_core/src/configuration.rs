use crate::theme::detect_theme_mode;
use crate::{Error, Result};
#[cfg(not(windows))]
use dirs::home_dir;
// On Windows std::env::home_dir respects USERPROFILE before consulting the
// system profile directory, including in isolated subprocesses.
use indicatif::ProgressStyle;
use rsql_formatters::FormatterOptions;
use serde::Deserialize;
use std::cell::Cell;
use std::env;
#[cfg(windows)]
use std::env::home_dir;
use std::fs::{OpenOptions, create_dir_all, read_to_string};
use std::io::{self, IsTerminal, Write};
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::str::FromStr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tracing::level_filters::LevelFilter;
use tracing::subscriber::Interest;
use tracing::{debug, warn};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_indicatif::IndicatifLayer;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::{Context, Filter, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

pub(crate) static DEFAULT_CONFIG: &str =
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/resources/rsql.toml"));

const DEFAULT_DARK_THEME: &str = "Solarized (dark)";
const DEFAULT_LIGHT_THEME: &str = "Solarized (light)";
const THEME_DETECTION_TIMEOUT: Duration = Duration::from_millis(15);

static GLOBAL_PROGRESS_SUPPRESSIONS: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static LOCAL_PROGRESS_SUPPRESSIONS: Cell<usize> = const { Cell::new(0) };
}

/// RAII guard that suppresses terminal progress bars across all threads until dropped.
///
/// Used while an interactive line editor owns the terminal so concurrent background
/// tracing spans cannot overwrite the active prompt. File logging is unaffected.
#[derive(Debug)]
pub struct ProgressGuard {
    counter: &'static AtomicUsize,
}

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Suppresses terminal progress indicators across all threads until the returned guard
/// is dropped.
///
/// Tracing events and spans continue to be recorded to the configured log file.
#[must_use]
pub fn suppress_progress() -> ProgressGuard {
    GLOBAL_PROGRESS_SUPPRESSIONS.fetch_add(1, Ordering::AcqRel);
    ProgressGuard {
        counter: &GLOBAL_PROGRESS_SUPPRESSIONS,
    }
}

/// RAII guard that suppresses terminal progress bars on the current thread until dropped.
///
/// File logging is unaffected. This guard is intentionally `!Send` so thread-local
/// suppression counts always stay balanced on the originating thread.
#[derive(Debug)]
pub struct LocalProgressGuard {
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for LocalProgressGuard {
    fn drop(&mut self) {
        LOCAL_PROGRESS_SUPPRESSIONS.with(|count| {
            count.set(count.get().saturating_sub(1));
        });
    }
}

/// Suppresses terminal progress indicators for spans created on the current thread
/// until the returned guard is dropped.
///
/// Tracing events and spans continue to be recorded to the configured log file.
#[must_use]
pub fn suppress_local_progress() -> LocalProgressGuard {
    LOCAL_PROGRESS_SUPPRESSIONS.with(|count| {
        count.set(count.get().saturating_add(1));
    });
    LocalProgressGuard {
        _not_send: PhantomData,
    }
}

/// Returns `true` if terminal progress indicators are currently suppressed globally or on
/// the current thread.
#[must_use]
pub fn is_progress_suppressed() -> bool {
    GLOBAL_PROGRESS_SUPPRESSIONS.load(Ordering::Acquire) > 0
        || LOCAL_PROGRESS_SUPPRESSIONS.with(|count| count.get() > 0)
}

#[derive(Debug)]
struct ProgressFilter {
    global_suppressions: &'static AtomicUsize,
}

impl ProgressFilter {
    const fn new(global_suppressions: &'static AtomicUsize) -> Self {
        Self {
            global_suppressions,
        }
    }

    fn is_suppressed(&self) -> bool {
        self.global_suppressions.load(Ordering::Acquire) > 0
            || LOCAL_PROGRESS_SUPPRESSIONS.with(|count| count.get() > 0)
    }
}

impl<S: tracing::Subscriber> Filter<S> for ProgressFilter {
    fn enabled(&self, meta: &tracing::Metadata<'_>, _: &Context<'_, S>) -> bool {
        if !meta.is_span() || self.is_suppressed() {
            return false;
        }
        if meta.fields().field("indicatif.pb_show").is_some() {
            return true;
        }
        if meta.fields().field("indicatif.pb_hide").is_some() {
            return false;
        }
        true
    }

    fn callsite_enabled(&self, meta: &'static tracing::Metadata<'static>) -> Interest {
        if !meta.is_span() {
            return Interest::never();
        }
        if meta.fields().field("indicatif.pb_hide").is_some()
            && meta.fields().field("indicatif.pb_show").is_none()
        {
            return Interest::never();
        }
        // Span progress suppression is toggled dynamically (e.g. during interactive readline
        // and on background threads), so callsites must re-check `enabled` per span.
        Interest::sometimes()
    }
}

/// A builder for creating a [`Configuration`] instance.
///
/// # Examples
///
/// ```
/// use rsql_core::ConfigurationBuilder;
///
/// let configuration = ConfigurationBuilder::new("my_app", "1.0.0")
///     .with_results_format("json")
///     .with_results_limit(50)
///     .build();
///
/// assert_eq!(configuration.program_name, "my_app");
/// assert_eq!(configuration.results_format, "json");
/// assert_eq!(configuration.results_limit, 50);
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigurationBuilder {
    configuration: Configuration,
    pending_theme: Option<(String, String)>,
    detect_theme: bool,
    load_error: Option<String>,
}

impl Default for ConfigurationBuilder {
    fn default() -> Self {
        Self {
            configuration: Configuration::default(),
            pending_theme: None,
            detect_theme: true,
            load_error: None,
        }
    }
}

impl ConfigurationBuilder {
    /// Creates a new [`ConfigurationBuilder`] with the given `program_name` and `version`.
    pub fn new<S: Into<String>>(program_name: S, version: S) -> Self {
        let mut configuration = Configuration::default();
        let program_name = program_name.into();
        let version = version.into();

        configuration.program_name = program_name;
        configuration.version = version;

        Self {
            configuration,
            pending_theme: None,
            detect_theme: true,
            load_error: None,
        }
    }

    /// Returns the configured configuration directory without building or initializing tracing.
    #[must_use]
    pub fn config_dir(&self) -> Option<&Path> {
        self.configuration.config_dir.as_deref()
    }

    /// Returns the configured program name.
    #[must_use]
    pub const fn program_name(&self) -> &str {
        self.configuration.program_name.as_str()
    }

    /// Returns the configured results format.
    #[must_use]
    pub const fn results_format(&self) -> &str {
        self.configuration.results_format.as_str()
    }

    /// Returns the configured command identifier prefix.
    #[must_use]
    pub const fn command_identifier(&self) -> &str {
        self.configuration.command_identifier.as_str()
    }

    /// Returns the configured echo mode.
    #[must_use]
    pub const fn echo(&self) -> &EchoMode {
        &self.configuration.echo
    }

    /// Returns whether automatic light/dark theme detection is enabled.
    #[must_use]
    pub const fn detect_theme(&self) -> bool {
        self.detect_theme
    }

    /// Returns whether non-SQL dot-commands are disabled.
    #[must_use]
    pub const fn sql_only(&self) -> bool {
        self.configuration.sql_only
    }

    /// Returns any configuration load or validation error recorded by [`Self::with_config`] or
    /// [`Self::with_config_dir`].
    #[must_use]
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Controls whether automatic terminal/OS light/dark theme detection runs during [`build`](Self::build)
    /// when no fixed `shell.theme` is configured.
    #[must_use]
    pub const fn with_theme_detection(mut self, detect_theme: bool) -> Self {
        self.detect_theme = detect_theme;
        self
    }

    /// Initialize configuration from the configuration file. The configuration file is located
    /// in the user's home directory in a hidden directory named after the program name
    /// (e.g. `.rsql`). The configuration file is named after the program name with a `.toml`
    /// extension (e.g. `rsql.toml`).
    ///
    /// If the user's home directory is unavailable, configuration file loading is skipped and
    /// `config_dir` remains `None`, while defaults and environment variables are still applied.
    ///
    /// If the configuration file does not exist, it is created with the default configuration.
    #[must_use]
    pub fn with_config(mut self) -> Self {
        if let Some(home_dir) = home_dir() {
            let config_dir = home_dir.join(format!(".{}", self.configuration.program_name));
            return self.with_config_dir(config_dir);
        }
        warn!(
            "Home directory is unavailable; loading configuration from defaults and environment variables only"
        );
        match ConfigFile::new(&self.configuration.program_name, None)
            .and_then(|config_file| config_file.load_configuration(&mut self.configuration))
        {
            Ok(pending_theme) => {
                self.pending_theme = pending_theme;
                self.load_error = None;
            }
            Err(error) => {
                let message = error.to_string();
                warn!("Unable to load configuration: {message}");
                self.load_error = Some(message);
            }
        }
        self
    }

    /// Initialize configuration from a configuration file in the provided `config_dir`.
    /// The configuration file is named after the program name with a `.toml` extension
    /// (e.g. `rsql.toml`).
    ///
    /// If the configuration file does not exist, it is created with the default configuration.
    #[must_use]
    pub fn with_config_dir<P: Into<PathBuf>>(mut self, config_dir: P) -> Self {
        let config_dir = config_dir.into();
        self.configuration.config_dir = Some(config_dir.clone());
        match ConfigFile::new(&self.configuration.program_name, Some(config_dir))
            .and_then(|config_file| config_file.load_configuration(&mut self.configuration))
        {
            Ok(pending_theme) => {
                self.pending_theme = pending_theme;
                self.load_error = None;
            }
            Err(error) => {
                let message = error.to_string();
                warn!("Unable to load configuration: {message}");
                self.load_error = Some(message);
            }
        }
        self
    }

    /// Set whether AI coding agent mode is active.
    #[must_use]
    pub const fn with_agent_mode(mut self, agent_mode: bool) -> Self {
        self.configuration.agent_mode = agent_mode;
        self
    }

    /// Set the bail on error to use.
    #[must_use]
    pub const fn with_bail_on_error(mut self, bail_on_error: bool) -> Self {
        self.configuration.bail_on_error = bail_on_error;
        self
    }

    /// Set the color value.
    #[must_use]
    pub const fn with_color(mut self, color: bool) -> Self {
        self.configuration.color = color;
        self
    }

    /// Set the command identifier value.
    #[must_use]
    pub fn with_command_identifier<S: Into<String>>(mut self, command_identifier: S) -> Self {
        self.configuration.command_identifier = command_identifier.into();
        self
    }

    /// Set the echo value.
    #[must_use]
    pub const fn with_echo(mut self, echo: EchoMode) -> Self {
        self.configuration.echo = echo;
        self
    }

    /// Set the log level to use.
    #[must_use]
    pub const fn with_log_level(mut self, log_level: LevelFilter) -> Self {
        self.configuration.log_level = log_level;
        self
    }

    /// Set the log directory to use.
    #[must_use]
    pub fn with_log_dir<P: Into<PathBuf>>(mut self, log_dir: P) -> Self {
        self.configuration.log_dir = Some(log_dir.into());
        self
    }

    /// Set the log rotation to use.
    #[must_use]
    pub const fn with_log_rotation(mut self, log_rotation: Rotation) -> Self {
        self.configuration.log_rotation = log_rotation;
        self
    }

    /// Set the locale to use.
    #[must_use]
    pub fn with_locale<S: Into<String>>(mut self, locale: S) -> Self {
        self.configuration.locale = locale.into();
        self
    }

    /// Set the edit mode to use.
    #[must_use]
    pub const fn with_edit_mode(mut self, edit_mode: EditMode) -> Self {
        self.configuration.edit_mode = edit_mode;
        self
    }

    /// Set the history to use.
    #[must_use]
    pub const fn with_history(mut self, history: bool) -> Self {
        self.configuration.history = history;
        self
    }

    /// Set the history file to use.
    #[must_use]
    pub fn with_history_file<P: Into<PathBuf>>(mut self, history_file: P) -> Self {
        self.configuration.history_file = Some(history_file.into());
        self
    }

    /// Set the history limit to use.
    #[must_use]
    pub const fn with_history_limit(mut self, history_limit: usize) -> Self {
        self.configuration.history_limit = history_limit;
        self
    }

    /// Set the history ignore dups to use.
    #[must_use]
    pub const fn with_history_ignore_dups(mut self, history_ignore_dups: bool) -> Self {
        self.configuration.history_ignore_dups = history_ignore_dups;
        self
    }

    /// Set the theme to use.
    #[must_use]
    pub fn with_theme<S: Into<String>>(mut self, theme: S) -> Self {
        self.configuration.theme = theme.into();
        self.pending_theme = None;
        self
    }

    /// Set the display of rows changed.
    #[must_use]
    pub const fn with_results_changes(mut self, results_changes: bool) -> Self {
        self.configuration.results_changes = results_changes;
        self
    }

    /// Set the display of the results' footer.
    #[must_use]
    pub const fn with_results_footer(mut self, results_footer: bool) -> Self {
        self.configuration.results_footer = results_footer;
        self
    }

    /// Set the results format to use.
    #[must_use]
    pub fn with_results_format<S: Into<String>>(mut self, results_format: S) -> Self {
        self.configuration.results_format = results_format.into();
        self
    }

    /// Set the display of the results' header.
    #[must_use]
    pub const fn with_results_header(mut self, results_header: bool) -> Self {
        self.configuration.results_header = results_header;
        self
    }

    /// Set whether read-only SQL enforcement is enabled.
    #[must_use]
    pub const fn with_read_only(mut self, read_only: bool) -> Self {
        self.configuration.read_only = read_only;
        self
    }

    /// Set whether non-SQL dot-commands are disabled.
    #[must_use]
    pub const fn with_sql_only(mut self, sql_only: bool) -> Self {
        self.configuration.sql_only = sql_only;
        self
    }

    /// Set the maximum execution duration for each SQL statement (`None` or zero for no timeout).
    #[must_use]
    pub fn with_query_timeout(mut self, query_timeout: Option<Duration>) -> Self {
        self.configuration.query_timeout = query_timeout.filter(|duration| !duration.is_zero());
        self
    }

    /// Set the limit for the number of results returned.
    #[must_use]
    pub const fn with_results_limit(mut self, results_limit: usize) -> Self {
        self.configuration.results_limit = results_limit;
        self
    }

    /// Set the maximum byte length for individual result cells (`0` for no limit).
    #[must_use]
    pub const fn with_results_max_cell_bytes(mut self, results_max_cell_bytes: usize) -> Self {
        self.configuration.results_max_cell_bytes = results_max_cell_bytes;
        self
    }

    /// Set the display of rows returned.
    #[must_use]
    pub const fn with_results_rows(mut self, results_rows: bool) -> Self {
        self.configuration.results_rows = results_rows;
        self
    }

    /// Set the display of the results' timer.
    #[must_use]
    pub const fn with_results_timer(mut self, results_timer: bool) -> Self {
        self.configuration.results_timer = results_timer;
        self
    }

    /// Enable or disable smart SQL completions.
    #[must_use]
    pub const fn with_smart_completions(mut self, smart_completions: bool) -> Self {
        self.configuration.smart_completions = smart_completions;
        self
    }

    /// Build a [`Configuration`] instance and initialize the global `tracing` subscriber
    /// (skipped during tests when `log_level` is [`LevelFilter::OFF`]).
    ///
    /// If loading or validating the configuration file failed, a warning is written to `stderr`
    /// and logged once tracing is initialized. Prefer [`Self::try_build`] when configuration
    /// errors must fail closed.
    #[must_use]
    pub fn build(mut self) -> Configuration {
        if let Some((dark_theme, light_theme)) = self.pending_theme.take() {
            self.configuration.theme = resolve_pending_theme(
                self.detect_theme,
                self.configuration.color,
                stdout_supports_color(),
                dark_theme,
                light_theme,
                detect_theme_mode,
            );
        }
        if !cfg!(test) || self.configuration.log_level != LevelFilter::OFF {
            drop(create_subscriber(&self.configuration).try_init());
        }
        if let Some(error) = self.load_error {
            warn!("Unable to load configuration: {error}");
            drop(writeln!(
                io::stderr(),
                "Warning: unable to load configuration: {error}"
            ));
        }
        self.configuration
    }

    /// Build a [`Configuration`] instance, returning an error if loading or validating the
    /// configuration file or environment variables failed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Configuration`] if [`Self::with_config`] or [`Self::with_config_dir`]
    /// encountered a configuration parse or validation error.
    pub fn try_build(mut self) -> Result<Configuration> {
        if let Some(error) = self.load_error {
            return Err(Error::Configuration(error));
        }
        if let Some((dark_theme, light_theme)) = self.pending_theme.take() {
            self.configuration.theme = resolve_pending_theme(
                self.detect_theme,
                self.configuration.color,
                stdout_supports_color(),
                dark_theme,
                light_theme,
                detect_theme_mode,
            );
        }
        if !cfg!(test) || self.configuration.log_level != LevelFilter::OFF {
            drop(create_subscriber(&self.configuration).try_init());
        }
        Ok(self.configuration)
    }
}

fn resolve_pending_theme(
    detect_theme: bool,
    color: bool,
    stdout_color: bool,
    dark_theme: String,
    light_theme: String,
    detect: fn(Duration) -> dark_light::Mode,
) -> String {
    if detect_theme && color && stdout_color {
        match detect(THEME_DETECTION_TIMEOUT) {
            dark_light::Mode::Light => light_theme,
            dark_light::Mode::Dark | dark_light::Mode::Unspecified => dark_theme,
        }
    } else {
        dark_theme
    }
}

#[cfg(not(target_family = "wasm"))]
fn stdout_supports_color() -> bool {
    supports_color::on(supports_color::Stream::Stdout).is_some()
}

#[cfg(target_family = "wasm")]
const fn stdout_supports_color() -> bool {
    false
}

/// Restricts permissions on `path` to owner-only (`0o600`) on Unix platforms when the file exists.
#[cfg(unix)]
pub fn restrict_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(metadata) = std::fs::symlink_metadata(path)
        && metadata.file_type().is_file()
    {
        drop(std::fs::set_permissions(
            path,
            std::fs::Permissions::from_mode(0o600),
        ));
    }
}

/// Restricts permissions on `path` to owner-only (`0o600`) on Unix platforms when the file exists.
#[cfg(not(unix))]
pub const fn restrict_file_permissions(_path: &Path) {}

fn create_subscriber(
    configuration: &Configuration,
) -> impl tracing::Subscriber + Send + Sync + use<> {
    let enable_progress =
        io::stderr().is_terminal() && env::var_os("TERM").is_none_or(|term| term != "dumb");
    create_subscriber_with_progress(configuration, enable_progress)
}

fn progress_style(template: &str) -> ProgressStyle {
    ProgressStyle::with_template(template)
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars("=> ")
}

fn create_subscriber_with_progress(
    configuration: &Configuration,
    enable_progress: bool,
) -> impl tracing::Subscriber + Send + Sync + use<> {
    let file_appender = configuration
        .log_dir
        .as_ref()
        .filter(|_| configuration.log_level != LevelFilter::OFF)
        .and_then(|log_dir| {
            match RollingFileAppender::builder()
                .rotation(configuration.log_rotation.clone())
                .filename_prefix(&configuration.program_name)
                .build(log_dir)
            {
                Ok(appender) => Some(appender),
                Err(error) => {
                    warn!("Unable to create log file appender: {error}");
                    None
                }
            }
        });
    let log_level = if file_appender.is_some() {
        configuration.log_level
    } else {
        LevelFilter::OFF
    };
    let log_layer = file_appender
        .map(|appender| tracing_subscriber::fmt::layer().with_writer(appender))
        // Filter before formatting, including spans enabled only for progress bars.
        .with_filter(log_level);
    let indicatif_layer = enable_progress.then(|| {
        let progress_style = progress_style(
            "{span_child_prefix}{spinner} {span_name} [{elapsed_precise}] [{wide_bar}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})",
        );
        IndicatifLayer::new()
            .with_progress_style(progress_style)
            .with_max_progress_bars(7, None)
            // Progress bars consume spans, not events. Enabling events here would activate
            // expensive dependency diagnostics, including Ristretto's per-instruction tracing.
            .with_filter(ProgressFilter::new(&GLOBAL_PROGRESS_SUPPRESSIONS))
    });
    tracing_subscriber::registry()
        .with(log_layer)
        .with(indicatif_layer)
        // Per-layer filters can still return a positive event_enabled! hint. Apply the
        // event level globally as well so disabled diagnostics do no preparatory work.
        .with(filter_fn(move |metadata| {
            (enable_progress && metadata.is_span()) || log_level >= *metadata.level()
        }))
}

/// The echo mode for the application.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EchoMode {
    /// Echo executed SQL statements and commands to output.
    On,
    /// Echo executed SQL statements and commands prefixed with the shell prompt.
    Prompt,
    /// Do not echo executed SQL statements or commands.
    Off,
}

impl FromStr for EchoMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "true" => Ok(Self::On),
            "prompt" => Ok(Self::Prompt),
            "false" => Ok(Self::Off),
            _ => Err(format!("Invalid echo mode: {s}")),
        }
    }
}

/// The line-editing keymap mode for the interactive shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditMode {
    /// Emacs keymap.
    Emacs,
    /// Vi keymap.
    Vi,
}

/// The configuration for the application.
#[derive(Clone, Debug, Eq, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "configuration mirrors independent boolean CLI and config file flags"
)]
pub struct Configuration {
    /// The name of the application (used for config, log, and history file names).
    pub program_name: String,
    /// The version string of the application.
    pub version: String,
    /// The directory containing the application configuration file.
    pub config_dir: Option<PathBuf>,
    /// Whether AI coding agent mode is active.
    pub agent_mode: bool,
    /// Whether to exit immediately after an error occurs.
    pub bail_on_error: bool,
    /// Whether only read-only SQL statements are permitted.
    pub read_only: bool,
    /// Whether REPL dot-commands are disabled so only SQL statements may run.
    pub sql_only: bool,
    /// Optional per-statement execution timeout.
    pub query_timeout: Option<Duration>,
    /// Whether ANSI color output is enabled.
    pub color: bool,
    /// The prefix string that identifies REPL commands (e.g. `.`).
    pub command_identifier: String,
    /// The echo mode for displaying executed input.
    pub echo: EchoMode,
    /// The minimum tracing log level written to log files.
    pub log_level: LevelFilter,
    /// The directory where rolling log files are written.
    pub log_dir: Option<PathBuf>,
    /// The rolling rotation interval for log files.
    pub log_rotation: Rotation,
    /// The locale code used for messages and value formatting (e.g. `"en"`).
    pub locale: String,
    /// The line-editing keymap mode (`Emacs` or `Vi`).
    pub edit_mode: EditMode,
    /// Whether persistent command history is enabled.
    pub history: bool,
    /// The path to the persistent command history file.
    pub history_file: Option<PathBuf>,
    /// The maximum number of entries retained in command history.
    pub history_limit: usize,
    /// Whether duplicate consecutive history entries are ignored.
    pub history_ignore_dups: bool,
    /// The syntax-highlighting color theme name.
    pub theme: String,
    /// Whether to display the count of modified rows for DML statements.
    pub results_changes: bool,
    /// Whether to display the result footer (row count and elapsed time).
    pub results_footer: bool,
    /// The name of the active result formatter (e.g. `"psql"`, `"json"`).
    pub results_format: String,
    /// Whether to display column headers in query results.
    pub results_header: bool,
    /// The maximum number of rows returned per query (`0` for no limit).
    pub results_limit: usize,
    /// The maximum byte length for individual cell values (`0` for no limit).
    pub results_max_cell_bytes: usize,
    /// Whether to display the row count in the result footer.
    pub results_rows: bool,
    /// Whether to display the query execution duration in the result footer.
    pub results_timer: bool,
    /// Whether context-aware SQL completions are enabled.
    pub smart_completions: bool,
}

impl Default for Configuration {
    fn default() -> Self {
        Self {
            program_name: String::new(),
            version: String::new(),
            config_dir: None,
            agent_mode: false,
            bail_on_error: false,
            read_only: false,
            sql_only: false,
            query_timeout: None,
            color: true,
            command_identifier: ".".to_string(),
            echo: EchoMode::Off,
            log_level: LevelFilter::OFF,
            log_dir: None,
            log_rotation: Rotation::DAILY,
            locale: "en".to_string(),
            edit_mode: EditMode::Emacs,
            history: false,
            history_file: None,
            history_limit: 1000,
            history_ignore_dups: true,
            theme: "Solarized (dark)".to_string(),
            results_changes: true,
            results_footer: true,
            results_format: "psql".to_string(),
            results_header: true,
            results_limit: 100,
            results_max_cell_bytes: 0,
            results_rows: true,
            results_timer: true,
            smart_completions: true,
        }
    }
}

impl Configuration {
    /// Builds a [`FormatterOptions`] populated from the current configuration.
    #[must_use]
    pub fn get_formatter_options(&self) -> FormatterOptions {
        FormatterOptions {
            changes: self.results_changes,
            color: self.color,
            elapsed: Duration::default(),
            footer: self.results_footer,
            header: self.results_header,
            locale: self.locale.clone(),
            max_cell_bytes: self.results_max_cell_bytes,
            rows: self.results_rows,
            theme: self.theme.clone(),
            timer: self.results_timer,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawConfigFile {
    global: RawGlobalConfig,
    log: RawLogConfig,
    shell: RawShellConfig,
    results: RawResultsConfig,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawGlobalConfig {
    locale: Option<String>,
    bail_on_error: Option<bool>,
    read_only: Option<bool>,
    sql_only: Option<bool>,
    timeout: Option<RawTimeout>,
    color: Option<bool>,
    command_identifier: Option<String>,
    echo: Option<RawEcho>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawTimeout {
    String(String),
    Integer(i64),
}

impl RawTimeout {
    fn to_timeout_string(&self) -> String {
        match self {
            Self::String(value) => value.clone(),
            Self::Integer(value) => value.to_string(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawEcho {
    Bool(bool),
    String(String),
}

impl RawEcho {
    fn to_echo_mode(&self) -> EchoMode {
        match self {
            Self::Bool(true) => EchoMode::On,
            Self::Bool(false) => EchoMode::Off,
            Self::String(value) => EchoMode::from_str(value.as_str()).unwrap_or(EchoMode::Off),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawLogConfig {
    level: Option<String>,
    rotation: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawShellConfig {
    edit_mode: Option<String>,
    history: RawHistoryConfig,
    smart: RawSmartConfig,
    theme: Option<RawTheme>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawHistoryConfig {
    enabled: Option<bool>,
    limit: Option<usize>,
    ignore_dups: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawSmartConfig {
    completions: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawTheme {
    Fixed(String),
    Adaptive {
        light: Option<String>,
        dark: Option<String>,
    },
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct RawResultsConfig {
    changes: Option<bool>,
    footer: Option<bool>,
    format: Option<String>,
    header: Option<bool>,
    limit: Option<usize>,
    max_cell_bytes: Option<usize>,
    rows: Option<bool>,
    timer: Option<bool>,
}

const fn double_underscore_env_suffix(single_suffix: &str) -> Option<&'static str> {
    match single_suffix.as_bytes() {
        b"GLOBAL_LOCALE" => Some("GLOBAL__LOCALE"),
        b"GLOBAL_BAIL_ON_ERROR" => Some("GLOBAL__BAIL_ON_ERROR"),
        b"GLOBAL_READ_ONLY" => Some("GLOBAL__READ_ONLY"),
        b"GLOBAL_SQL_ONLY" => Some("GLOBAL__SQL_ONLY"),
        b"GLOBAL_TIMEOUT" => Some("GLOBAL__TIMEOUT"),
        b"GLOBAL_COLOR" => Some("GLOBAL__COLOR"),
        b"GLOBAL_COMMAND_IDENTIFIER" => Some("GLOBAL__COMMAND_IDENTIFIER"),
        b"GLOBAL_ECHO" => Some("GLOBAL__ECHO"),
        b"LOG_LEVEL" => Some("LOG__LEVEL"),
        b"LOG_ROTATION" => Some("LOG__ROTATION"),
        b"SHELL_EDIT_MODE" => Some("SHELL__EDIT_MODE"),
        b"SHELL_HISTORY_ENABLED" => Some("SHELL__HISTORY__ENABLED"),
        b"SHELL_HISTORY_IGNORE_DUPS" => Some("SHELL__HISTORY__IGNORE_DUPS"),
        b"SHELL_HISTORY_LIMIT" => Some("SHELL__HISTORY__LIMIT"),
        b"SHELL_SMART_COMPLETIONS" => Some("SHELL__SMART__COMPLETIONS"),
        b"SHELL_THEME" => Some("SHELL__THEME"),
        b"SHELL_THEME_LIGHT" => Some("SHELL__THEME__LIGHT"),
        b"SHELL_THEME_DARK" => Some("SHELL__THEME__DARK"),
        b"RESULTS_CHANGES" => Some("RESULTS__CHANGES"),
        b"RESULTS_FOOTER" => Some("RESULTS__FOOTER"),
        b"RESULTS_FORMAT" => Some("RESULTS__FORMAT"),
        b"RESULTS_HEADER" => Some("RESULTS__HEADER"),
        b"RESULTS_LIMIT" => Some("RESULTS__LIMIT"),
        b"RESULTS_MAX_CELL_BYTES" => Some("RESULTS__MAX_CELL_BYTES"),
        b"RESULTS_ROWS" => Some("RESULTS__ROWS"),
        b"RESULTS_TIMER" => Some("RESULTS__TIMER"),
        _ => None,
    }
}

/// The configuration file for the application.
#[derive(Debug)]
struct ConfigFile {
    program_name: String,
    config_dir: Option<PathBuf>,
    env_prefix: String,
    raw: RawConfigFile,
}

impl ConfigFile {
    fn new<S: Into<String>>(program_name: S, config_dir: Option<PathBuf>) -> Result<Self> {
        let program_name = program_name.into();
        let env_prefix = program_name.to_uppercase().replace('-', "_");
        debug!("Configuration environment prefix: {env_prefix}");

        let raw = if let Some(config_dir) = &config_dir {
            let configuration_file = config_dir.join(format!("{program_name}.toml"));
            let mut should_read_file = configuration_file.exists();
            if !should_read_file {
                let write_default = || -> io::Result<()> {
                    create_dir_all(config_dir)?;
                    let mut file = OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&configuration_file)?;
                    file.write_all(DEFAULT_CONFIG.as_bytes())
                };
                match write_default() {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        should_read_file = true;
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                        ) =>
                    {
                        warn!(
                            "Unable to create default configuration file '{}': {error}; using defaults and environment variables",
                            configuration_file.display()
                        );
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            if should_read_file {
                debug!("Configuration file: {}", configuration_file.display());
                let contents = read_to_string(&configuration_file)?;
                toml::from_str(&contents).map_err(|error| {
                    Error::Configuration(format!("Invalid configuration: {error}"))
                })?
            } else {
                RawConfigFile::default()
            }
        } else {
            RawConfigFile::default()
        };

        Ok(Self {
            program_name,
            config_dir,
            env_prefix,
            raw,
        })
    }

    fn env_str(&self, key: &str) -> Option<String> {
        env::var(format!("{}_{key}", self.env_prefix))
            .ok()
            .or_else(|| {
                let double_key = double_underscore_env_suffix(key)?;
                env::var(format!("{}__{double_key}", self.env_prefix)).ok()
            })
    }

    fn env_bool(&self, key: &str) -> Option<bool> {
        parse_env_bool(self.env_str(key)?.as_str())
    }

    fn env_usize(&self, key: &str) -> Option<usize> {
        self.env_str(key)?.trim().parse().ok()
    }

    #[expect(
        clippy::too_many_lines,
        reason = "maps all configuration sections and environment overrides into Configuration"
    )]
    fn load_configuration(
        self,
        configuration: &mut Configuration,
    ) -> Result<Option<(String, String)>> {
        let global = &self.raw.global;
        let log = &self.raw.log;
        let shell = &self.raw.shell;
        let results = &self.raw.results;

        if let Some(bail_on_error) = self
            .env_bool("GLOBAL_BAIL_ON_ERROR")
            .or(global.bail_on_error)
        {
            configuration.bail_on_error = bail_on_error;
        }
        if let Some(read_only) = self.env_bool("GLOBAL_READ_ONLY").or(global.read_only) {
            configuration.read_only = read_only;
        }
        if let Some(sql_only) = self.env_bool("GLOBAL_SQL_ONLY").or(global.sql_only) {
            configuration.sql_only = sql_only;
        }
        if let Some(timeout) = self
            .env_str("GLOBAL_TIMEOUT")
            .or_else(|| global.timeout.as_ref().map(RawTimeout::to_timeout_string))
        {
            let trimmed = timeout.trim();
            if trimmed.is_empty() {
                configuration.query_timeout = None;
            } else {
                let duration = parse_duration(trimmed)?;
                configuration.query_timeout = (!duration.is_zero()).then_some(duration);
            }
        }
        if let Some(color) = self.env_bool("GLOBAL_COLOR").or(global.color) {
            configuration.color = color;
        }
        if let Some(command_identifier) = self
            .env_str("GLOBAL_COMMAND_IDENTIFIER")
            .or_else(|| global.command_identifier.clone())
        {
            configuration.command_identifier = command_identifier;
        }
        if let Some(echo) = self.env_str("GLOBAL_ECHO") {
            configuration.echo = EchoMode::from_str(echo.as_str()).unwrap_or(EchoMode::Off);
        } else if let Some(echo) = &global.echo {
            configuration.echo = echo.to_echo_mode();
        }

        let log_level = self
            .env_str("LOG_LEVEL")
            .or_else(|| log.level.clone())
            .unwrap_or_else(|| "info".to_string());
        configuration.log_level = LevelFilter::from_str(log_level.as_str())?;

        configuration.log_dir = self.config_dir.as_ref().map(|dir| dir.join("logs"));

        let log_rotation = self
            .env_str("LOG_ROTATION")
            .or_else(|| log.rotation.clone())
            .unwrap_or_else(|| "daily".to_string());
        configuration.log_rotation = match log_rotation.as_str() {
            "minutely" => Rotation::MINUTELY,
            "hourly" => Rotation::HOURLY,
            "daily" => Rotation::DAILY,
            "never" => Rotation::NEVER,
            rotation => {
                return Err(Error::Configuration(format!(
                    "Invalid log.rotation: {rotation}"
                )));
            }
        };

        let configured_locale = self
            .env_str("GLOBAL_LOCALE")
            .or_else(|| global.locale.clone());
        configuration.locale = resolve_locale(configured_locale.as_deref());

        let edit_mode = self
            .env_str("SHELL_EDIT_MODE")
            .or_else(|| shell.edit_mode.clone())
            .unwrap_or_else(|| "emacs".to_string());
        configuration.edit_mode = match edit_mode.as_str() {
            "emacs" => EditMode::Emacs,
            "vi" => EditMode::Vi,
            mode => {
                return Err(Error::Configuration(format!(
                    "Invalid shell.edit_mode: {mode}"
                )));
            }
        };

        configuration.history = self
            .env_bool("SHELL_HISTORY_ENABLED")
            .or(shell.history.enabled)
            .unwrap_or(true);
        if let Some(config_dir) = &self.config_dir {
            let history_file = config_dir.join(format!("{}.history", self.program_name));
            restrict_file_permissions(&history_file);
            configuration.history_file = Some(history_file);
        } else {
            configuration.history_file = None;
        }
        if let Some(history_limit) = self
            .env_usize("SHELL_HISTORY_LIMIT")
            .or(shell.history.limit)
        {
            configuration.history_limit = history_limit;
        }
        if let Some(history_ignore_dups) = self
            .env_bool("SHELL_HISTORY_IGNORE_DUPS")
            .or(shell.history.ignore_dups)
        {
            configuration.history_ignore_dups = history_ignore_dups;
        }
        if let Some(smart_completions) = self
            .env_bool("SHELL_SMART_COMPLETIONS")
            .or(shell.smart.completions)
        {
            configuration.smart_completions = smart_completions;
        }

        let (theme, pending_theme) = resolve_theme_config(
            self.env_str("SHELL_THEME"),
            self.env_str("SHELL_THEME_DARK"),
            self.env_str("SHELL_THEME_LIGHT"),
            shell.theme.as_ref(),
        );
        configuration.theme = theme;

        if let Some(results_changes) = self.env_bool("RESULTS_CHANGES").or(results.changes) {
            configuration.results_changes = results_changes;
        }
        if let Some(results_footer) = self.env_bool("RESULTS_FOOTER").or(results.footer) {
            configuration.results_footer = results_footer;
        }
        if let Some(results_format) = self
            .env_str("RESULTS_FORMAT")
            .or_else(|| results.format.clone())
        {
            configuration.results_format = results_format;
        }
        if let Some(results_header) = self.env_bool("RESULTS_HEADER").or(results.header) {
            configuration.results_header = results_header;
        }
        if let Some(results_limit) = self.env_usize("RESULTS_LIMIT").or(results.limit) {
            configuration.results_limit = results_limit;
        }
        if let Some(results_max_cell_bytes) = self
            .env_usize("RESULTS_MAX_CELL_BYTES")
            .or(results.max_cell_bytes)
        {
            configuration.results_max_cell_bytes = results_max_cell_bytes;
        }
        if let Some(results_rows) = self.env_bool("RESULTS_ROWS").or(results.rows) {
            configuration.results_rows = results_rows;
        }
        if let Some(results_timer) = self.env_bool("RESULTS_TIMER").or(results.timer) {
            configuration.results_timer = results_timer;
        }

        Ok(pending_theme)
    }
}

fn parse_env_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn resolve_theme_config(
    env_fixed: Option<String>,
    env_dark: Option<String>,
    env_light: Option<String>,
    shell_theme: Option<&RawTheme>,
) -> (String, Option<(String, String)>) {
    if let Some(fixed_theme) = env_fixed {
        return (fixed_theme, None);
    }
    match shell_theme {
        Some(RawTheme::Fixed(fixed_theme)) => (fixed_theme.clone(), None),
        Some(RawTheme::Adaptive { light, dark }) => {
            let dark_theme = env_dark
                .or_else(|| dark.clone())
                .unwrap_or_else(|| DEFAULT_DARK_THEME.to_string());
            let light_theme = env_light
                .or_else(|| light.clone())
                .unwrap_or_else(|| DEFAULT_LIGHT_THEME.to_string());
            (dark_theme.clone(), Some((dark_theme, light_theme)))
        }
        None => {
            let dark_theme = env_dark.unwrap_or_else(|| DEFAULT_DARK_THEME.to_string());
            let light_theme = env_light.unwrap_or_else(|| DEFAULT_LIGHT_THEME.to_string());
            (dark_theme.clone(), Some((dark_theme, light_theme)))
        }
    }
}

fn detect_env_locale() -> Option<String> {
    detect_env_locale_with(|var| env::var(var).ok())
}

fn detect_env_locale_with(lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        let Some(value) = lookup(var) else {
            continue;
        };
        let trimmed = value.trim();
        if trimmed.is_empty() {
            continue;
        }
        let base = trimmed.split(['.', '@']).next().unwrap_or(trimmed).trim();
        if base.is_empty() {
            continue;
        }
        if base.eq_ignore_ascii_case("C") || base.eq_ignore_ascii_case("POSIX") {
            return Some(String::from("en"));
        }
        return Some(base.to_string());
    }
    None
}

fn resolve_locale(configured: Option<&str>) -> String {
    resolve_locale_with(configured, detect_env_locale, sys_locale::get_locale)
}

fn resolve_locale_with(
    configured: Option<&str>,
    env_locale: impl FnOnce() -> Option<String>,
    sys_locale: impl FnOnce() -> Option<String>,
) -> String {
    let locale = configured.map_or_else(
        || {
            env_locale()
                .or_else(sys_locale)
                .unwrap_or_else(|| String::from("en"))
        },
        ToString::to_string,
    );
    let mut parts: Vec<&str> = locale
        .split(|c: char| !c.is_alphanumeric())
        .filter(|&s| !s.is_empty())
        .collect();
    let locales = rsql_formatters::available_locales();

    while !parts.is_empty() {
        let candidate = parts.join("-");
        if locales.iter().any(|l| l == &candidate) {
            return candidate;
        }
        parts.pop();
    }

    warn!("Invalid locale: {locale}; defaulting to \"en\"");
    "en".to_string()
}

/// Maximum accepted duration for [`parse_duration`] (365 days), preventing timer instant
/// overflow when adding durations to [`std::time::Instant`] or `tokio::time::Instant`.
const MAX_PARSED_DURATION: Duration = Duration::from_hours(8760);
/// Parses a human-friendly duration string into a [`Duration`].
///
/// Supported suffixes: `ms` (milliseconds), `s` (seconds), `m` (minutes), `h` (hours).
/// Plain integers without a suffix are interpreted as seconds. `"0"` and `"0s"` return
/// [`Duration::ZERO`].
///
/// # Errors
///
/// Returns an error if the input is empty, not a valid non-negative duration, or exceeds the
/// maximum allowed duration (365 days).
pub fn parse_duration(input: &str) -> Result<Duration> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidDuration(
            "Duration cannot be empty".to_string(),
        ));
    }

    let duration = if let Some(ms) = trimmed.strip_suffix("ms") {
        let value: u64 = ms.trim().parse().map_err(|error| {
            Error::InvalidDuration(format!("Invalid duration '{input}': {error}"))
        })?;
        Duration::from_millis(value)
    } else if let Some(secs) = trimmed.strip_suffix('s') {
        let value: u64 = secs.trim().parse().map_err(|error| {
            Error::InvalidDuration(format!("Invalid duration '{input}': {error}"))
        })?;
        Duration::from_secs(value)
    } else if let Some(mins) = trimmed.strip_suffix('m') {
        let value: u64 = mins.trim().parse().map_err(|error| {
            Error::InvalidDuration(format!("Invalid duration '{input}': {error}"))
        })?;
        let secs = value.checked_mul(60).ok_or_else(|| {
            Error::InvalidDuration(format!(
                "Duration '{input}' exceeds maximum supported value"
            ))
        })?;
        Duration::from_secs(secs)
    } else if let Some(hours) = trimmed.strip_suffix('h') {
        let value: u64 = hours.trim().parse().map_err(|error| {
            Error::InvalidDuration(format!("Invalid duration '{input}': {error}"))
        })?;
        let secs = value.checked_mul(3600).ok_or_else(|| {
            Error::InvalidDuration(format!(
                "Duration '{input}' exceeds maximum supported value"
            ))
        })?;
        Duration::from_secs(secs)
    } else {
        let secs: u64 = trimmed.parse().map_err(|error| {
            Error::InvalidDuration(format!("Invalid duration '{input}': {error}"))
        })?;
        Duration::from_secs(secs)
    };

    if duration > MAX_PARSED_DURATION {
        return Err(Error::InvalidDuration(format!(
            "Duration '{input}' exceeds maximum supported duration of 365 days"
        )));
    }
    Ok(duration)
}

#[cfg(test)]
mod test {
    use super::*;
    use std::sync::{Arc, Mutex};

    static GLOBAL_PROGRESS_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[derive(Clone, Debug)]
    struct SpanCounterLayer {
        count: Arc<AtomicUsize>,
    }

    impl<S: tracing::Subscriber> Layer<S> for SpanCounterLayer {
        fn on_new_span(
            &self,
            _attrs: &tracing::span::Attributes<'_>,
            _id: &tracing::span::Id,
            _ctx: Context<'_, S>,
        ) {
            self.count.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn test_subscriber_filters_events_and_preserves_progress_spans() {
        let _lock = GLOBAL_PROGRESS_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let directory = tempfile::tempdir().expect("unable to create tempdir");
        for level in [LevelFilter::OFF, LevelFilter::INFO, LevelFilter::DEBUG] {
            let configuration = Configuration {
                program_name: "tracing-test".into(),
                log_dir: Some(directory.path().to_path_buf()),
                log_level: level,
                ..Configuration::default()
            };
            tracing::subscriber::with_default(
                create_subscriber_with_progress(&configuration, true),
                || {
                    assert_eq!(
                        tracing::event_enabled!(tracing::Level::INFO),
                        level >= LevelFilter::INFO
                    );
                    assert_eq!(
                        tracing::event_enabled!(tracing::Level::DEBUG),
                        level >= LevelFilter::DEBUG
                    );
                    assert!(!tracing::event_enabled!(tracing::Level::TRACE));
                    assert!(!tracing::info_span!("connect").is_disabled());
                    // Opening more spans than max_progress_bars must not panic when stderr is not a TTY.
                    let spans: Vec<_> = (0..16)
                        .map(|index| tracing::info_span!("concurrent", index))
                        .collect();
                    for span in &spans {
                        let _guard = span.enter();
                    }
                    drop(spans);
                },
            );
            tracing::subscriber::with_default(create_subscriber(&configuration), || {
                assert_eq!(
                    tracing::event_enabled!(tracing::Level::INFO),
                    level >= LevelFilter::INFO
                );
                let spans: Vec<_> = (0..16)
                    .map(|index| tracing::info_span!("non_tty", index))
                    .collect();
                for span in &spans {
                    let _guard = span.enter();
                }
                drop(spans);
            });
        }
    }

    #[test]
    fn test_subscriber_filters_events_when_log_file_cannot_be_created() {
        let _lock = GLOBAL_PROGRESS_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let file = tempfile::NamedTempFile::new().expect("unable to create tempfile");
        let configuration = Configuration {
            program_name: "tracing-test".into(),
            log_dir: Some(file.path().to_path_buf()),
            log_level: LevelFilter::INFO,
            ..Configuration::default()
        };
        tracing::subscriber::with_default(
            create_subscriber_with_progress(&configuration, true),
            || {
                assert!(!tracing::event_enabled!(tracing::Level::DEBUG));
                assert!(!tracing::info_span!("connect").is_disabled());
            },
        );
    }

    #[test]
    fn test_subscriber_skips_log_file_in_cwd_when_log_dir_is_none() {
        let prefix = format!("rsql-no-log-dir-test-{}", std::process::id());
        let cwd = env::current_dir().expect("unable to read current_dir");
        let has_matching_file = || {
            std::fs::read_dir(&cwd)
                .expect("unable to list current_dir")
                .filter_map(std::result::Result::ok)
                .any(|entry| {
                    entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| name.starts_with(&prefix))
                })
        };
        assert!(!has_matching_file());

        let configuration = Configuration {
            program_name: prefix.clone(),
            log_dir: None,
            log_level: LevelFilter::INFO,
            ..Configuration::default()
        };
        tracing::subscriber::with_default(
            create_subscriber_with_progress(&configuration, true),
            || {
                assert!(!tracing::event_enabled!(tracing::Level::INFO));
                tracing::info!("should not create rolling log file in cwd");
                assert!(!tracing::info_span!("connect").is_disabled());
            },
        );

        assert!(
            !has_matching_file(),
            "no rolling log file with prefix '{prefix}' should be created in CWD when log_dir is None"
        );
    }

    #[test]
    fn test_configuration_builder() {
        let program_name = "test";
        let version = "1.2.3";
        let bail_on_error = true;
        let color = true;
        let command_identifier = "\\";
        let echo = EchoMode::On;
        let log_level = LevelFilter::OFF;
        let log_dir = ".rsql/logs";
        let log_rotation = Rotation::MINUTELY;
        let locale = "es";
        let edit_mode = EditMode::Vi;
        let history = true;
        let history_file = ".rsql/history.txt";
        let history_limit = 42;
        let history_ignore_dups = false;
        let theme = "Solarized (light)";
        let results_changes = false;
        let results_footer = false;
        let results_format = "psql".to_string();
        let results_header = false;
        let results_limit = 42;
        let results_rows = false;
        let results_timer = false;
        let smart_completions = true;

        let configuration = ConfigurationBuilder::new(program_name, version)
            .with_agent_mode(true)
            .with_bail_on_error(bail_on_error)
            .with_color(color)
            .with_command_identifier(command_identifier)
            .with_echo(echo.clone())
            .with_log_level(log_level)
            .with_log_dir(log_dir)
            .with_log_rotation(log_rotation.clone())
            .with_locale(locale)
            .with_edit_mode(edit_mode)
            .with_history(history)
            .with_history_file(history_file)
            .with_history_limit(history_limit)
            .with_history_ignore_dups(history_ignore_dups)
            .with_theme(theme)
            .with_results_changes(results_changes)
            .with_results_footer(results_footer)
            .with_results_format(results_format.clone())
            .with_results_header(results_header)
            .with_results_limit(results_limit)
            .with_results_rows(results_rows)
            .with_results_timer(results_timer)
            .with_smart_completions(smart_completions)
            .build();

        assert_eq!(configuration.program_name, program_name);
        assert_eq!(configuration.version, version);
        assert!(configuration.agent_mode);
        assert_eq!(configuration.bail_on_error, bail_on_error);
        assert_eq!(configuration.color, color);
        assert_eq!(configuration.command_identifier, command_identifier);
        assert_eq!(configuration.echo, echo);
        assert_eq!(configuration.log_level, log_level);
        assert_eq!(
            configuration.log_dir.expect("log_dir").to_string_lossy(),
            log_dir
        );
        assert_eq!(configuration.log_rotation, log_rotation);
        assert_eq!(configuration.locale, locale);
        assert_eq!(configuration.edit_mode, edit_mode);
        assert_eq!(configuration.history, history);
        assert_eq!(
            configuration
                .history_file
                .expect("history_file")
                .to_string_lossy(),
            history_file
        );
        assert_eq!(configuration.history_limit, history_limit);
        assert_eq!(configuration.history_ignore_dups, history_ignore_dups);
        assert_eq!(configuration.theme, theme);
        assert_eq!(configuration.results_changes, results_changes);
        assert_eq!(configuration.results_footer, results_footer);
        assert_eq!(configuration.results_format, results_format);
        assert_eq!(configuration.results_header, results_header);
        assert_eq!(configuration.results_limit, results_limit);
        assert_eq!(configuration.results_rows, results_rows);
        assert_eq!(configuration.results_timer, results_timer);
    }

    #[test]
    fn test_default_configuration() {
        let configuration = Configuration::default();
        assert_eq!(configuration.program_name, "");
        assert_eq!(configuration.version, "");
        assert_eq!(configuration.config_dir, None);
        assert!(!configuration.agent_mode);
        assert!(!configuration.bail_on_error);
        assert!(configuration.color);
        assert_eq!(configuration.command_identifier, ".");
        assert_eq!(configuration.log_level, LevelFilter::OFF);
        assert_eq!(configuration.log_dir, None);
        assert_eq!(configuration.log_rotation, Rotation::DAILY);
        assert_eq!(configuration.locale, "en".to_string());
        assert_eq!(configuration.edit_mode, EditMode::Emacs);
        assert!(!configuration.history);
        assert_eq!(configuration.history_file, None);
        assert_eq!(configuration.history_limit, 1000);
        assert!(configuration.history_ignore_dups);
        assert_eq!(configuration.theme, "Solarized (dark)");
        assert!(configuration.results_changes);
        assert!(configuration.results_footer);
        assert_eq!(configuration.results_format, "psql".to_string());
        assert!(configuration.results_header);
        assert_eq!(configuration.results_limit, 100);
        assert!(configuration.results_rows);
        assert!(configuration.results_timer);
    }

    #[test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )]
    fn test_configuration_file_and_logging() -> Result<()> {
        let config_dir = tempfile::tempdir()?;
        let configuration = ConfigurationBuilder::new("rsql-test", "1.0.0")
            .with_config_dir(config_dir.path())
            .build();

        assert_eq!(configuration.log_level, LevelFilter::INFO);
        assert_eq!(configuration.log_dir, Some(config_dir.path().join("logs")));
        assert_eq!(
            configuration.history_file,
            Some(config_dir.path().join("rsql-test.history"))
        );
        assert!(config_dir.path().join("rsql-test.toml").exists());
        Ok(())
    }

    #[test]
    fn test_get_locale_accepts_non_english_locales() {
        assert_eq!(resolve_locale(Some("de")), "de");
        assert_eq!(resolve_locale(Some("fr_FR")), "fr");
        assert_eq!(resolve_locale(Some("xx-INVALID")), "en");
    }

    #[test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )]
    fn test_invalid_configuration_directory_is_ignored() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let configuration =
            ConfigurationBuilder::new("rsql-test", "1.0.0").with_config_dir(file.path());

        assert_eq!(
            configuration.configuration.config_dir,
            Some(file.path().to_path_buf())
        );
        Ok(())
    }

    #[test]
    fn test_parse_duration() {
        assert_eq!(parse_duration("0").unwrap(), Duration::ZERO);
        assert_eq!(parse_duration("30").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("15s").unwrap(), Duration::from_secs(15));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert!(parse_duration("").is_err());
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("-5s").is_err());
    }

    #[test]
    fn test_guardrail_configuration_builder() {
        let config = ConfigurationBuilder::new("rsql", "1.0.0")
            .with_read_only(true)
            .with_sql_only(true)
            .with_query_timeout(Some(Duration::from_secs(10)))
            .with_results_max_cell_bytes(512)
            .build();
        assert!(config.read_only);
        assert!(config.sql_only);
        assert_eq!(config.query_timeout, Some(Duration::from_secs(10)));
        assert_eq!(config.results_max_cell_bytes, 512);
        assert_eq!(config.get_formatter_options().max_cell_bytes, 512);

        let zero_timeout = ConfigurationBuilder::new("rsql", "1.0.0")
            .with_query_timeout(Some(Duration::ZERO))
            .build();
        assert_eq!(zero_timeout.query_timeout, None);
    }

    #[test]
    fn test_load_configuration_all_options_and_errors() {
        let dir = tempfile::tempdir().unwrap();
        let toml_path = dir.path().join("custom.toml");
        std::fs::write(
            &toml_path,
            r#"
[global]
bail_on_error = true
read_only = true
sql_only = true
timeout = "12s"
color = false
command_identifier = "\\"
echo = "prompt"
locale = "en"

[log]
level = "info"
rotation = "hourly"

[shell]
edit_mode = "vi"
theme = "Solarized (dark)"

[shell.history]
enabled = false
limit = 50
ignore_dups = false

[shell.smart]
completions = false

[results]
changes = false
footer = false
format = "json"
header = false
limit = 25
max_cell_bytes = 128
rows = false
timer = false
"#,
        )
        .unwrap();

        let cfg = ConfigurationBuilder::new("custom", "1.0.0")
            .with_config_dir(dir.path())
            .build();
        assert!(cfg.bail_on_error);
        assert!(cfg.read_only);
        assert!(cfg.sql_only);
        assert_eq!(cfg.query_timeout, Some(Duration::from_secs(12)));
        assert!(!cfg.color);
        assert_eq!(cfg.command_identifier, "\\");
        assert_eq!(cfg.echo, EchoMode::Prompt);
        assert_eq!(cfg.log_level, LevelFilter::INFO);
        assert_eq!(cfg.log_rotation, Rotation::HOURLY);
        assert_eq!(cfg.edit_mode, EditMode::Vi);
        assert_eq!(cfg.theme, "Solarized (dark)");
        assert!(!cfg.history);
        assert_eq!(cfg.history_limit, 50);
        assert!(!cfg.history_ignore_dups);
        assert!(!cfg.smart_completions);
        assert!(!cfg.results_changes);
        assert!(!cfg.results_footer);
        assert_eq!(cfg.results_format, "json");
        assert!(!cfg.results_header);
        assert_eq!(cfg.results_limit, 25);
        assert_eq!(cfg.results_max_cell_bytes, 128);
        assert!(!cfg.results_rows);
        assert!(!cfg.results_timer);
    }

    #[test]
    fn test_load_configuration_rotations_edit_modes_and_durations() {
        // Exercise minutely, never, invalid rotation, and invalid edit_mode
        for (rotation, edit_mode, expect_err) in [
            ("minutely", "emacs", false),
            ("never", "emacs", false),
            ("weekly", "emacs", true),
            ("daily", "nano", true),
        ] {
            let d = tempfile::tempdir().unwrap();
            std::fs::write(
                d.path().join("app.toml"),
                format!(
                    "[log]\nrotation = \"{rotation}\"\n[shell]\nedit_mode = \"{edit_mode}\"\ntheme = \"Solarized (dark)\"\n"
                ),
            )
            .unwrap();
            let cf = ConfigFile::new("app", Some(d.path().to_path_buf())).unwrap();
            let mut c = Configuration::default();
            assert_eq!(cf.load_configuration(&mut c).is_err(), expect_err);
        }

        // Parse duration error cases on suffixes
        assert!(parse_duration("xms").is_err());
        assert!(parse_duration("xm").is_err());
        assert!(parse_duration("xh").is_err());
    }

    #[test]
    fn test_builder_accessors_and_disabled_theme_detection() {
        let default_builder = ConfigurationBuilder::default();
        assert_eq!(default_builder.program_name(), "");
        assert_eq!(default_builder.config_dir(), None);

        let dir = tempfile::tempdir().unwrap();
        let builder = ConfigurationBuilder::new("rsql-fast", "1.0.0")
            .with_config_dir(dir.path())
            .with_sql_only(true)
            .with_theme_detection(false);
        assert_eq!(builder.config_dir(), Some(dir.path()));
        assert_eq!(builder.program_name(), "rsql-fast");
        assert_eq!(builder.results_format(), "psql");
        assert_eq!(builder.command_identifier(), ".");
        assert_eq!(builder.echo(), &EchoMode::Off);
        assert!(builder.sql_only());
        assert!(!builder.detect_theme());
        let cfg = builder.build();
        assert_eq!(cfg.theme, DEFAULT_DARK_THEME);
    }

    #[test]
    fn test_resolve_pending_theme_and_raw_config_helpers() {
        assert_eq!(
            resolve_pending_theme(
                true,
                true,
                true,
                "dark".to_string(),
                "light".to_string(),
                |_| dark_light::Mode::Light,
            ),
            "light"
        );
        assert_eq!(
            resolve_pending_theme(
                true,
                true,
                true,
                "dark".to_string(),
                "light".to_string(),
                |_| dark_light::Mode::Dark,
            ),
            "dark"
        );
        assert_eq!(
            resolve_pending_theme(
                true,
                true,
                true,
                "dark".to_string(),
                "light".to_string(),
                |_| dark_light::Mode::Unspecified,
            ),
            "dark"
        );
        assert_eq!(
            resolve_pending_theme(
                false,
                true,
                true,
                "dark".to_string(),
                "light".to_string(),
                |_| dark_light::Mode::Light,
            ),
            "dark"
        );

        assert_eq!(EchoMode::from_str("true"), Ok(EchoMode::On));
        assert_eq!(EchoMode::from_str("false"), Ok(EchoMode::Off));
        assert!(EchoMode::from_str("invalid").is_err());
        assert_eq!(RawEcho::Bool(true).to_echo_mode(), EchoMode::On);
        assert_eq!(RawEcho::Bool(false).to_echo_mode(), EchoMode::Off);
        assert_eq!(
            RawEcho::String("prompt".to_string()).to_echo_mode(),
            EchoMode::Prompt
        );

        for value in ["true", "1", "yes", "on", " TRUE "] {
            assert_eq!(parse_env_bool(value), Some(true));
        }
        for value in ["false", "0", "no", "off", " FALSE "] {
            assert_eq!(parse_env_bool(value), Some(false));
        }
        assert_eq!(parse_env_bool("invalid"), None);
    }

    #[test]
    fn test_resolve_theme_config() {
        assert_eq!(
            resolve_theme_config(Some("FixedEnv".to_string()), None, None, None),
            ("FixedEnv".to_string(), None)
        );
        assert_eq!(
            resolve_theme_config(
                None,
                None,
                None,
                Some(&RawTheme::Adaptive {
                    light: Some("MyLight".to_string()),
                    dark: Some("MyDark".to_string()),
                }),
            ),
            (
                "MyDark".to_string(),
                Some(("MyDark".to_string(), "MyLight".to_string()))
            )
        );
        assert_eq!(
            resolve_theme_config(
                None,
                None,
                None,
                Some(&RawTheme::Adaptive {
                    light: None,
                    dark: None,
                }),
            ),
            (
                DEFAULT_DARK_THEME.to_string(),
                Some((
                    DEFAULT_DARK_THEME.to_string(),
                    DEFAULT_LIGHT_THEME.to_string()
                ))
            )
        );
        assert_eq!(
            resolve_theme_config(
                None,
                Some("EnvDark".to_string()),
                Some("EnvLight".to_string()),
                None,
            ),
            (
                "EnvDark".to_string(),
                Some(("EnvDark".to_string(), "EnvLight".to_string()))
            )
        );
    }

    fn resolve_locale_with_env_spy(env_vars: &[(&str, &str)]) -> (String, bool) {
        let mut sys_locale_called = false;
        let locale = resolve_locale_with(
            None,
            || {
                detect_env_locale_with(|var| {
                    env_vars
                        .iter()
                        .find(|(key, _)| *key == var)
                        .map(|(_, value)| (*value).to_string())
                })
            },
            || {
                sys_locale_called = true;
                Some("de_DE".to_string())
            },
        );
        (locale, sys_locale_called)
    }

    #[test]
    fn test_invalid_toml_and_env_locale_detection() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bad.toml"), "not = [valid toml").unwrap();
        assert!(ConfigFile::new("bad", Some(dir.path().to_path_buf())).is_err());

        // Empty/whitespace LC_ALL and LC_MESSAGES fall through to LANG
        assert_eq!(
            resolve_locale_with_env_spy(&[
                ("LC_ALL", ""),
                ("LC_MESSAGES", "   "),
                ("LANG", "fr_FR.UTF-8"),
            ]),
            ("fr".to_string(), false)
        );

        // Missing env vars fall back to sys_locale
        assert_eq!(resolve_locale_with_env_spy(&[]), ("de".to_string(), true));

        // Empty base before '.' falls through
        assert_eq!(
            detect_env_locale_with(|var| {
                [("LC_ALL", ".UTF-8"), ("LANG", "es_ES.UTF-8")]
                    .iter()
                    .find(|(key, _)| *key == var)
                    .map(|(_, value)| (*value).to_string())
            }),
            Some("es_ES".to_string())
        );

        assert_eq!(detect_env_locale_with(|_| None), None);
        assert_ne!(resolve_locale(None), "");
        assert_eq!(resolve_locale_with(None, || None, || None), "en");
        assert_eq!(
            resolve_locale_with(
                None,
                || detect_env_locale_with(|_| Some(String::new())),
                || Some("fr_FR".to_string()),
            ),
            "fr"
        );
    }

    #[test]
    fn test_detect_env_locale_posix_precedence() {
        for lc_all in [
            "C",
            "c",
            "C.UTF-8",
            "POSIX",
            "posix",
            "POSIX.UTF-8",
            "C@euro",
        ] {
            let (locale, sys_locale_called) = resolve_locale_with_env_spy(&[
                ("LC_ALL", lc_all),
                ("LC_MESSAGES", "fr_FR.UTF-8"),
                ("LANG", "de_DE.UTF-8"),
            ]);
            assert_eq!(locale, "en", "LC_ALL={lc_all} must override LANG");
            assert!(
                !sys_locale_called,
                "sys_locale must not be consulted when LC_ALL={lc_all}"
            );
        }

        // LC_MESSAGES=C overrides LANG without consulting sys_locale
        assert_eq!(
            resolve_locale_with_env_spy(&[("LC_MESSAGES", "C"), ("LANG", "de_DE.UTF-8")]),
            ("en".to_string(), false)
        );

        // LANG=C.UTF-8 resolves directly to "en" without consulting sys_locale
        assert_eq!(
            resolve_locale_with_env_spy(&[("LANG", "C.UTF-8")]),
            ("en".to_string(), false)
        );
    }

    #[test]
    fn test_blank_timeout_leaves_defaults_intact() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("app.toml"),
            "[global]\nread_only = true\ntimeout = '  '",
        )
        .unwrap();
        let cfg = ConfigurationBuilder::new("app", "1.0.0")
            .with_config_dir(dir.path())
            .with_theme_detection(false)
            .build();
        assert!(cfg.read_only);
        assert_eq!(cfg.query_timeout, Configuration::default().query_timeout);
    }

    #[test]
    fn test_load_configuration_integer_timeout_preserves_guardrails() {
        // `timeout = 0` disables timeout without invalidating the rest of `rsql.toml`.
        let dir_zero = tempfile::tempdir().unwrap();
        std::fs::write(
            dir_zero.path().join("app.toml"),
            r"
[global]
read_only = true
sql_only = true
timeout = 0
",
        )
        .unwrap();
        let cfg_zero = ConfigurationBuilder::new("app", "1.0.0")
            .with_config_dir(dir_zero.path())
            .with_theme_detection(false)
            .build();
        assert!(cfg_zero.read_only);
        assert!(cfg_zero.sql_only);
        assert_eq!(cfg_zero.query_timeout, None);

        // `timeout = 30` configures a 30-second timeout and preserves all other guardrails.
        let dir_secs = tempfile::tempdir().unwrap();
        std::fs::write(
            dir_secs.path().join("app.toml"),
            r"
[global]
read_only = true
sql_only = true
timeout = 30
",
        )
        .unwrap();
        let cfg_secs = ConfigurationBuilder::new("app", "1.0.0")
            .with_config_dir(dir_secs.path())
            .with_theme_detection(false)
            .build();
        assert!(cfg_secs.read_only);
        assert!(cfg_secs.sql_only);
        assert_eq!(cfg_secs.query_timeout, Some(Duration::from_secs(30)));

        // Negative integer timeouts still fail duration validation.
        let dir_neg = tempfile::tempdir().unwrap();
        std::fs::write(
            dir_neg.path().join("app.toml"),
            r"
[global]
timeout = -5
",
        )
        .unwrap();
        let config_file = ConfigFile::new("app", Some(dir_neg.path().to_path_buf())).unwrap();
        let mut negative_config = Configuration::default();
        assert!(
            config_file
                .load_configuration(&mut negative_config)
                .is_err()
        );
    }

    #[test]
    fn test_progress_filter_pb_hide_and_pb_show() {
        use tracing::field::Empty;

        struct DirectProgressFilterLayer(ProgressFilter);

        impl<S: tracing::Subscriber> Layer<S> for DirectProgressFilterLayer {
            fn register_callsite(
                &self,
                _metadata: &'static tracing::Metadata<'static>,
            ) -> Interest {
                Interest::sometimes()
            }

            fn enabled(&self, metadata: &tracing::Metadata<'_>, ctx: Context<'_, S>) -> bool {
                Filter::enabled(&self.0, metadata, &ctx)
            }
        }

        let invalid = "{bar:bad-width}";
        assert!(ProgressStyle::with_template(invalid).is_err());
        let _fallback = progress_style(invalid);
        let _lock = GLOBAL_PROGRESS_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let progress_spans = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry().with(
            SpanCounterLayer {
                count: Arc::clone(&progress_spans),
            }
            .with_filter(ProgressFilter::new(&GLOBAL_PROGRESS_SUPPRESSIONS)),
        );

        // Reuse the same callsites across filter changes. A cached decision
        // must not mask a change in suppression state or subscriber.
        let hidden_span = || tracing::info_span!("explicitly_hidden", "indicatif.pb_hide" = Empty);
        let shown_span = || tracing::info_span!("explicitly_shown", "indicatif.pb_show" = Empty);
        tracing::subscriber::with_default(subscriber, || {
            drop(hidden_span());
            assert_eq!(progress_spans.load(Ordering::Acquire), 0);

            drop(shown_span());
            assert_eq!(progress_spans.load(Ordering::Acquire), 1);

            tracing::info!("unsuppressed_event");
            assert_eq!(progress_spans.load(Ordering::Acquire), 1);

            let guard = suppress_progress();
            drop(shown_span());
            assert_eq!(progress_spans.load(Ordering::Acquire), 1);
            drop(guard);
        });

        let direct_subscriber = tracing_subscriber::registry().with(DirectProgressFilterLayer(
            ProgressFilter::new(&GLOBAL_PROGRESS_SUPPRESSIONS),
        ));
        tracing::subscriber::with_default(direct_subscriber, || {
            let hidden = hidden_span();
            assert!(hidden.is_disabled());
            let shown = shown_span();
            assert!(!shown.is_disabled());
        });
    }

    #[test]
    fn test_progress_suppression_global_preserves_file_logging() {
        let _lock = GLOBAL_PROGRESS_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!is_progress_suppressed());

        let log_dir = tempfile::tempdir().expect("unable to create tempdir");
        let appender = RollingFileAppender::builder()
            .rotation(Rotation::NEVER)
            .filename_prefix("progress-filter-global")
            .build(log_dir.path())
            .expect("unable to create file appender");
        let progress_spans = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(appender)
                    .with_filter(LevelFilter::INFO),
            )
            .with(
                SpanCounterLayer {
                    count: Arc::clone(&progress_spans),
                }
                .with_filter(ProgressFilter::new(&GLOBAL_PROGRESS_SUPPRESSIONS)),
            );

        let emit_sample_span = || {
            let span = tracing::info_span!("sample_global_operation");
            let _entered = span.enter();
        };

        tracing::subscriber::with_default(subscriber, || {
            emit_sample_span();
            assert_eq!(progress_spans.load(Ordering::Acquire), 1);

            // Global suppression blocks spans on the current thread and spawned threads,
            // including `parent: None`, while keeping file logging intact.
            let global_guard = suppress_progress();
            assert!(is_progress_suppressed());
            emit_sample_span();
            drop(tracing::debug_span!(parent: None, "Connection"));
            tracing::info!("logged_while_globally_suppressed");

            let dispatch = tracing::dispatcher::get_default(Clone::clone);
            std::thread::spawn(move || {
                tracing::dispatcher::with_default(&dispatch, || {
                    assert!(is_progress_suppressed());
                    drop(tracing::debug_span!(parent: None, "bg_thread_span"));
                });
            })
            .join()
            .expect("background thread must not panic");
            assert_eq!(progress_spans.load(Ordering::Acquire), 1);
            drop(global_guard);
            assert!(!is_progress_suppressed());

            // The exact same callsite re-enables after dropping the global guard.
            emit_sample_span();
            assert_eq!(progress_spans.load(Ordering::Acquire), 2);
        });

        let log_contents = std::fs::read_dir(log_dir.path())
            .expect("read log dir")
            .filter_map(std::result::Result::ok)
            .map(|entry| read_to_string(entry.path()).expect("read log file"))
            .collect::<String>();
        assert!(log_contents.contains("logged_while_globally_suppressed"));
    }

    #[test]
    fn test_progress_suppression_local_and_subscriber_recheck() {
        let _lock = GLOBAL_PROGRESS_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!is_progress_suppressed());

        let log_dir = tempfile::tempdir().expect("unable to create tempdir");
        let appender = RollingFileAppender::builder()
            .rotation(Rotation::NEVER)
            .filename_prefix("progress-filter-local")
            .build(log_dir.path())
            .expect("unable to create file appender");
        let progress_spans = Arc::new(AtomicUsize::new(0));
        let subscriber = tracing_subscriber::registry()
            .with(
                tracing_subscriber::fmt::layer()
                    .with_writer(appender)
                    .with_filter(LevelFilter::INFO),
            )
            .with(
                SpanCounterLayer {
                    count: Arc::clone(&progress_spans),
                }
                .with_filter(ProgressFilter::new(&GLOBAL_PROGRESS_SUPPRESSIONS)),
            );

        tracing::subscriber::with_default(subscriber, || {
            let local_guard = suppress_local_progress();
            assert!(is_progress_suppressed());
            drop(tracing::info_span!("local_suppressed_span"));
            drop(tracing::debug_span!(parent: None, "local_root_span"));
            tracing::info!("logged_while_locally_suppressed");
            assert_eq!(progress_spans.load(Ordering::Acquire), 0);

            let dispatch = tracing::dispatcher::get_default(Clone::clone);
            std::thread::spawn(move || {
                tracing::dispatcher::with_default(&dispatch, || {
                    assert!(!is_progress_suppressed());
                    drop(tracing::info_span!("other_thread_foreground"));
                });
            })
            .join()
            .expect("foreground thread must not panic");
            assert_eq!(progress_spans.load(Ordering::Acquire), 1);
            drop(local_guard);
            assert!(!is_progress_suppressed());
        });

        let log_contents = std::fs::read_dir(log_dir.path())
            .expect("read log dir")
            .filter_map(std::result::Result::ok)
            .map(|entry| read_to_string(entry.path()).expect("read log file"))
            .collect::<String>();
        assert!(log_contents.contains("logged_while_locally_suppressed"));

        // Verify the real `create_subscriber_with_progress` stack suppresses `IndicatifLayer`
        // progress bars while guarded and re-enables the exact same callsite afterward.
        let off_config = Configuration {
            program_name: "tracing-suppression-test".into(),
            log_level: LevelFilter::OFF,
            ..Configuration::default()
        };
        let measure_span_pb_elapsed = || {
            use tracing_indicatif::span_ext::IndicatifSpanExt;

            let span = tracing::info_span!("connect_recheck");
            let _entered = span.enter();
            std::thread::sleep(Duration::from_millis(20));
            span.pb_elapsed()
        };
        tracing::subscriber::with_default(
            create_subscriber_with_progress(&off_config, true),
            || {
                assert!(measure_span_pb_elapsed() > Duration::ZERO);
                let guard = suppress_progress();
                assert_eq!(measure_span_pb_elapsed(), Duration::ZERO);
                drop(guard);
                assert!(measure_span_pb_elapsed() > Duration::ZERO);
            },
        );
    }

    #[test]
    fn test_invalid_toml_records_load_error_and_try_build_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("broken.toml"), "[global\nread_only = true").unwrap();
        let builder = ConfigurationBuilder::new("broken", "1.0.0").with_config_dir(dir.path());
        assert!(builder.load_error().is_some());
        assert_eq!(builder.program_name(), "broken");
        assert_eq!(builder.config_dir(), Some(dir.path()));
        assert!(builder.try_build().is_err());
    }
}
