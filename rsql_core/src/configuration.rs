use crate::{Error, Result};
use config::{Config, FileFormat};
use dirs::home_dir;
use indicatif::ProgressStyle;
use rsql_formatters::FormatterOptions;
use std::env;
use std::fs::{OpenOptions, create_dir_all};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;
use tracing::level_filters::LevelFilter;
use tracing::{debug, warn};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_indicatif::IndicatifLayer;
use tracing_indicatif::filter::IndicatifFilter;
use tracing_subscriber::Layer;
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

pub(crate) static DEFAULT_CONFIG: &str =
    include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/resources/rsql.toml"));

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
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConfigurationBuilder {
    configuration: Configuration,
}

impl ConfigurationBuilder {
    /// Creates a new [`ConfigurationBuilder`] with the given `program_name` and `version`.
    pub fn new<S: Into<String>>(program_name: S, version: S) -> Self {
        let mut configuration = Configuration::default();
        let program_name = program_name.into();
        let version = version.into();

        configuration.program_name = program_name;
        configuration.version = version;

        Self { configuration }
    }

    /// Initialize configuration from the configuration file. The configuration file is located
    /// in the user's home directory in a hidden directory named after the program name
    /// (e.g. `.rsql`) or in the current working directory if the home directory is not
    /// available. The configuration file is named after the program name with a `.toml` extension
    /// (e.g. `rsql.toml`).
    ///
    /// If the configuration file does not exist, it is created with the default configuration.
    #[must_use]
    pub fn with_config(self) -> Self {
        let home_dir = home_dir().unwrap_or_else(|| env::current_dir().unwrap_or_default());
        let config_dir = home_dir.join(format!(".{}", self.configuration.program_name));
        self.with_config_dir(config_dir)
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
        if let Err(error) = ConfigFile::new(&self.configuration.program_name, &config_dir)
            .and_then(|config_file| config_file.load_configuration(&mut self.configuration))
        {
            warn!("Unable to load configuration: {error}");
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
    #[must_use]
    pub fn build(self) -> Configuration {
        if !cfg!(test) || self.configuration.log_level != LevelFilter::OFF {
            drop(create_subscriber(&self.configuration).try_init());
        }
        self.configuration
    }
}

fn create_subscriber(
    configuration: &Configuration,
) -> impl tracing::Subscriber + Send + Sync + use<> {
    let enable_progress =
        io::stderr().is_terminal() && env::var_os("TERM").is_none_or(|term| term != "dumb");
    create_subscriber_with_progress(configuration, enable_progress)
}

fn create_subscriber_with_progress(
    configuration: &Configuration,
    enable_progress: bool,
) -> impl tracing::Subscriber + Send + Sync + use<> {
    let file_appender = if configuration.log_level == LevelFilter::OFF {
        None
    } else {
        match RollingFileAppender::builder()
            .rotation(configuration.log_rotation.clone())
            .filename_prefix(&configuration.program_name)
            .build(configuration.log_dir.clone().unwrap_or_default())
        {
            Ok(appender) => Some(appender),
            Err(error) => {
                warn!("Unable to create log file appender: {error}");
                None
            }
        }
    };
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
        let progress_style = ProgressStyle::with_template(
            "{span_child_prefix}{spinner} {span_name} [{elapsed_precise}] [{wide_bar}] {bytes}/{total_bytes} ({bytes_per_sec}, {eta})",
        )
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars("=> ");
        IndicatifLayer::new()
            .with_progress_style(progress_style)
            .with_max_progress_bars(7, None)
            // Progress bars consume spans, not events. Enabling events here would activate
            // expensive dependency diagnostics, including Ristretto's per-instruction tracing.
            .with_filter(IndicatifFilter::new(true))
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

/// The configuration file for the application.
#[derive(Clone, Debug)]
struct ConfigFile {
    program_name: String,
    config_dir: PathBuf,
    config: Config,
}

impl ConfigFile {
    fn new<S: Into<String>, P: Into<PathBuf>>(program_name: S, config_dir: P) -> Result<Self> {
        let program_name = program_name.into();
        let config_dir = config_dir.into();

        create_dir_all(&config_dir)?;
        let configuration_file = config_dir.join(format!("{program_name}.toml"));

        // Create the configuration file if it does not exist
        if let Ok(mut file) = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&configuration_file)
        {
            file.write_all(DEFAULT_CONFIG.as_bytes())?;
        }

        let conf_file = configuration_file.to_string_lossy();
        debug!("Configuration file: {conf_file}");

        let prefix = program_name.to_uppercase().replace('-', "_");
        debug!("Configuration environment prefix: {prefix}");

        let config = Config::builder()
            .add_source(config::File::from_str(DEFAULT_CONFIG, FileFormat::Toml))
            .add_source(config::File::new(&conf_file, FileFormat::Toml))
            .add_source(config::Environment::with_prefix(prefix.as_str()).separator("_"))
            .build()?;

        Ok(Self {
            program_name,
            config_dir,
            config,
        })
    }

    fn load_configuration(&self, configuration: &mut Configuration) -> Result<()> {
        let config = &self.config;
        let config_dir = &self.config_dir;

        if let Ok(bail_on_error) = config.get::<bool>("global.bail_on_error") {
            configuration.bail_on_error = bail_on_error;
        }
        if let Ok(read_only) = config.get::<bool>("global.read_only") {
            configuration.read_only = read_only;
        }
        if let Ok(sql_only) = config.get::<bool>("global.sql_only") {
            configuration.sql_only = sql_only;
        }
        if let Ok(timeout) = config.get::<String>("global.timeout") {
            let trimmed = timeout.trim();
            if !trimmed.is_empty() {
                let duration = parse_duration(trimmed)?;
                configuration.query_timeout = (!duration.is_zero()).then_some(duration);
            }
        }
        if let Ok(color) = config.get::<bool>("global.color") {
            configuration.color = color;
        }
        if let Ok(command_identifier) = config.get::<String>("global.command_identifier") {
            configuration.command_identifier = command_identifier;
        }
        if let Ok(echo) = config.get::<String>("global.echo") {
            configuration.echo = EchoMode::from_str(echo.as_str()).unwrap_or(EchoMode::Off);
        }

        if let Ok(log_level) = config.get::<String>("log.level") {
            configuration.log_level = LevelFilter::from_str(log_level.as_str())?;
        }

        configuration.log_dir = Some(config_dir.join("logs"));

        configuration.log_rotation = match config.get::<String>("log.rotation")?.as_str() {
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

        configuration.locale = get_locale(config);

        configuration.edit_mode = match config.get::<String>("shell.edit_mode")?.as_str() {
            "emacs" => EditMode::Emacs,
            "vi" => EditMode::Vi,
            mode => {
                return Err(Error::Configuration(format!(
                    "Invalid shell.edit_mode: {mode}"
                )));
            }
        };

        if let Ok(history) = config.get("shell.history.enabled") {
            configuration.history = history;
        }
        let history_file = config_dir.join(format!("{}.history", self.program_name));
        configuration.history_file = Some(history_file);
        if let Ok(history_limit) = config.get("shell.history.limit") {
            configuration.history_limit = history_limit;
        }
        if let Ok(history_ignore_dups) = config.get("shell.history.ignore_dups") {
            configuration.history_ignore_dups = history_ignore_dups;
        }
        if let Ok(smart_completions) = config.get("shell.smart.completions") {
            configuration.smart_completions = smart_completions;
        }

        configuration.theme = theme(config)?;

        if let Ok(results_changes) = config.get::<bool>("results.changes") {
            configuration.results_changes = results_changes;
        }
        if let Ok(results_footer) = config.get::<bool>("results.footer") {
            configuration.results_footer = results_footer;
        }
        if let Ok(results_format) = config.get::<String>("results.format") {
            configuration.results_format = results_format;
        }
        if let Ok(results_header) = config.get::<bool>("results.header") {
            configuration.results_header = results_header;
        }
        if let Ok(results_limit) = config.get::<usize>("results.limit") {
            configuration.results_limit = results_limit;
        }
        if let Ok(results_max_cell_bytes) = config.get::<usize>("results.max_cell_bytes") {
            configuration.results_max_cell_bytes = results_max_cell_bytes;
        }
        if let Ok(results_rows) = config.get::<bool>("results.rows") {
            configuration.results_rows = results_rows;
        }
        if let Ok(results_timer) = config.get::<bool>("results.timer") {
            configuration.results_timer = results_timer;
        }

        Ok(())
    }
}

fn get_locale(config: &Config) -> String {
    let default_locale = sys_locale::get_locale().unwrap_or_else(|| String::from("en"));
    let locale = config.get("global.locale").unwrap_or(default_locale);
    let parts: Vec<&str> = locale
        .split(|c: char| !c.is_alphanumeric())
        .filter(|&s| !s.is_empty())
        .collect();
    let locales = rsql_formatters::available_locales();

    for i in (0..parts.len()).rev() {
        if let Some(locale_parts) = parts.get(..=i) {
            let locale = locale_parts.join("-");
            if locales.iter().any(|l| l == &locale) {
                return locale;
            }
        }
    }

    warn!("Invalid locale: {locale}; defaulting to \"en\"");
    "en".to_string()
}

fn theme(config: &Config) -> Result<String> {
    if let Ok(theme) = config.get("shell.theme") {
        return Ok(theme);
    }

    let timeout = Duration::from_millis(20);
    let mode = match termbg::theme(timeout) {
        Ok(termbg::Theme::Dark) => dark_light::Mode::Dark,
        Ok(termbg::Theme::Light) => dark_light::Mode::Light,
        Err(_) => dark_light::detect().unwrap_or(dark_light::Mode::Unspecified),
    };

    let config_key = match mode {
        dark_light::Mode::Dark | dark_light::Mode::Unspecified => "shell.theme.dark",
        dark_light::Mode::Light => "shell.theme.light",
    };

    Ok(config.get(config_key)?)
}

/// Parses a human-friendly duration string into a [`Duration`].
///
/// Supported suffixes: `ms` (milliseconds), `s` (seconds), `m` (minutes), `h` (hours).
/// Plain integers without a suffix are interpreted as seconds. `"0"` and `"0s"` return
/// [`Duration::ZERO`].
///
/// # Errors
///
/// Returns an error if the input is empty or not a valid non-negative duration.
pub fn parse_duration(input: &str) -> Result<Duration> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(Error::InvalidDuration(
            "Duration cannot be empty".to_string(),
        ));
    }

    if let Some(ms) = trimmed.strip_suffix("ms") {
        let value: u64 = ms.trim().parse().map_err(|error| {
            Error::InvalidDuration(format!("Invalid duration '{input}': {error}"))
        })?;
        return Ok(Duration::from_millis(value));
    }

    if let Some(secs) = trimmed.strip_suffix('s') {
        let value: u64 = secs.trim().parse().map_err(|error| {
            Error::InvalidDuration(format!("Invalid duration '{input}': {error}"))
        })?;
        return Ok(Duration::from_secs(value));
    }

    if let Some(mins) = trimmed.strip_suffix('m') {
        let value: u64 = mins.trim().parse().map_err(|error| {
            Error::InvalidDuration(format!("Invalid duration '{input}': {error}"))
        })?;
        return Ok(Duration::from_secs(value.saturating_mul(60)));
    }

    if let Some(hours) = trimmed.strip_suffix('h') {
        let value: u64 = hours.trim().parse().map_err(|error| {
            Error::InvalidDuration(format!("Invalid duration '{input}': {error}"))
        })?;
        return Ok(Duration::from_secs(value.saturating_mul(3600)));
    }

    let secs: u64 = trimmed
        .parse()
        .map_err(|error| Error::InvalidDuration(format!("Invalid duration '{input}': {error}")))?;
    Ok(Duration::from_secs(secs))
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_subscriber_filters_events_and_preserves_progress_spans() {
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
        let config_de = Config::builder()
            .set_override("global.locale", "de")
            .expect("valid config")
            .build()
            .expect("valid build");
        assert_eq!(get_locale(&config_de), "de");

        let config_fr = Config::builder()
            .set_override("global.locale", "fr_FR")
            .expect("valid config")
            .build()
            .expect("valid build");
        assert_eq!(get_locale(&config_fr), "fr");

        let config_invalid = Config::builder()
            .set_override("global.locale", "xx-INVALID")
            .expect("valid config")
            .build()
            .expect("valid build");
        assert_eq!(get_locale(&config_invalid), "en");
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
            let cf = ConfigFile::new("app", d.path()).unwrap();
            let mut c = Configuration::default();
            assert_eq!(cf.load_configuration(&mut c).is_err(), expect_err);
        }

        // Parse duration error cases on suffixes
        assert!(parse_duration("xms").is_err());
        assert!(parse_duration("xm").is_err());
        assert!(parse_duration("xh").is_err());
    }
}
