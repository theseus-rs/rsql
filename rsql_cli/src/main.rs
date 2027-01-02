#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![cfg_attr(
    test,
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

#[macro_use]
extern crate rust_i18n;

mod error;
mod profile;
mod update;
mod version;

use crate::error::{Error, Result};
use crate::profile::{ProfileArgs, execute_profile_command};
use crate::update::{fetch_available_update, prompt_and_apply_update, should_run_update_check};
use clap::{Parser, Subcommand, ValueEnum};
use colored::Colorize;
use rsql_core::{
    AgentMode, Configuration, ConfigurationBuilder, DetectedAgent, EchoMode, OsKeystore, Profile,
    ProfileStore, SecretStore, detect_agent, parse_duration, resolve_agent_mode,
    resolve_agent_output_format,
};
use rsql_repl::commands::{ShellCommand, help, quit};
use rsql_repl::shell::{ShellArgs, ShellBuilder};
use rsql_repl::writers::{Output, StdoutWriter};
use rust_i18n::t;
use serde::Serialize;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::{env, io};
use supports_color::Stream;
use tokio::sync::Notify;
use tracing::{Level, info, warn};

i18n!("locales", fallback = "en");

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum AgentFlag {
    #[default]
    Auto,
    Yes,
    No,
}

impl From<AgentFlag> for AgentMode {
    fn from(value: AgentFlag) -> Self {
        match value {
            AgentFlag::Auto => Self::Auto,
            AgentFlag::Yes => Self::Yes,
            AgentFlag::No => Self::No,
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum Color {
    #[default]
    Auto,
    Always,
    Never,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Manage named connection profiles and OS keystore secrets.
    Profile(ProfileArgs),
}

#[derive(Debug, Default, Parser)]
#[command(about = "A command-line SQL interface for databases, files, and cloud data sources.")]
#[expect(
    clippy::struct_field_names,
    reason = "matches clap CLI argument naming"
)]
pub(crate) struct Args {
    /// Optional management subcommand (e.g. `profile`).
    #[command(subcommand)]
    command: Option<Command>,

    /// The shell arguments.
    #[clap(flatten)]
    shell_args: ShellArgs,

    /// Override AI coding agent auto-detection (`auto`, `yes`, or `no`).
    #[arg(long, env = "RSQL_AGENT", default_value_t, value_enum)]
    agent: AgentFlag,

    /// Enable or disable color output.
    #[arg(long, env = "COLOR", default_value_t, value_enum)]
    color: Color,

    /// Disable the update check.
    #[arg(long, env = "DISABLE_UPDATE_CHECK")]
    disable_update_check: bool,

    /// Display the version of this tool.
    #[arg(long)]
    version: bool,
}

const DEFAULT_AGENT_MAX_CELL_BYTES: usize = 4096;

fn finish(result: Result<i32>, stderr: &mut dyn Write) -> i32 {
    match result {
        Ok(exit_code) => exit_code,
        Err(error) => {
            drop(writeln!(stderr, "Error: {error}"));
            1
        }
    }
}

fn main() {
    drop(dotenvy::dotenv());
    let args = Args::parse();
    std::process::exit(finish(run(args), &mut io::stderr()));
}

fn profile_directory(config_dir: Option<&Path>) -> std::path::PathBuf {
    config_dir.map_or_else(|| env::current_dir().unwrap_or_default(), Path::to_path_buf)
}

fn run(mut args: Args) -> Result<i32> {
    let program_name = "rsql";
    let version = env!("CARGO_PKG_VERSION");

    if args.command.is_none() && args.version {
        let configuration = Configuration {
            program_name: program_name.to_string(),
            version: version.to_string(),
            ..Default::default()
        };
        let mut stdout = io::stdout();
        writeln!(stdout, "{}", version::full(&configuration))?;
        return Ok(0);
    }

    let detected_agent = detect_agent();
    let configuration_builder = ConfigurationBuilder::new(program_name, version).with_config();
    let stdout_supports_color = supports_color::on(Stream::Stdout).is_some();

    if let Some(Command::Profile(profile_args)) = args.command.take() {
        let configuration = configure_from_args(
            configuration_builder.with_theme_detection(false),
            &args,
            None,
            detected_agent.as_ref(),
            stdout_supports_color,
        )?;
        let config_dir = profile_directory(configuration.config_dir.as_deref());
        let store = ProfileStore::new(config_dir, program_name);
        let keystore = OsKeystore::new();
        let mut stdout = io::stdout();
        return execute_profile_command(
            profile_args,
            &configuration,
            &store,
            &keystore,
            &mut stdout,
        );
    }

    let keystore = OsKeystore::new();
    let configuration = configure_with_profile(
        configuration_builder,
        &mut args,
        detected_agent.as_ref(),
        stdout_supports_color,
        &keystore,
    )?;
    let output = Output::new(Box::<StdoutWriter>::default());

    let worker_threads = std::thread::available_parallelism().map_or(2, |cores| cores.get().min(2));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .enable_all()
        .build()?;
    let result = runtime.block_on(execute(args, configuration, output));
    // Detach any lingering blocking tasks (e.g. stalled DNS lookups) so CLI exit never hangs.
    runtime.shutdown_background();
    result
}

fn configure_with_profile(
    configuration_builder: ConfigurationBuilder,
    args: &mut Args,
    detected_agent: Option<&DetectedAgent>,
    stdout_supports_color: bool,
    keystore: &dyn SecretStore,
) -> Result<Configuration> {
    let profile = if let Some(profile_name) = args.shell_args.profile.clone() {
        let config_dir = profile_directory(configuration_builder.config_dir());
        let store = ProfileStore::new(config_dir, configuration_builder.program_name());
        let Some(profile) = store.get(&profile_name)? else {
            return Err(Error::Message(format!(
                "Profile '{profile_name}' not found"
            )));
        };
        let resolved_url = store.resolve_url(&profile_name, &profile, keystore)?;
        args.shell_args.url = resolved_url;
        Some(profile)
    } else {
        None
    };

    configure_from_args(
        configuration_builder,
        args,
        profile.as_ref(),
        detected_agent,
        stdout_supports_color,
    )
}

fn apply_profile_overrides(
    mut configuration_builder: ConfigurationBuilder,
    profile: &Profile,
) -> Result<ConfigurationBuilder> {
    if let Some(format) = &profile.format {
        configuration_builder = configuration_builder.with_results_format(format);
    }
    if let Some(header) = profile.header {
        configuration_builder = configuration_builder.with_results_header(header);
    }
    if let Some(footer) = profile.footer {
        configuration_builder = configuration_builder.with_results_footer(footer);
    }
    if let Some(limit) = profile.limit {
        configuration_builder = configuration_builder.with_results_limit(limit);
    }
    if let Some(max_cell_bytes) = profile.max_cell_bytes {
        configuration_builder = configuration_builder.with_results_max_cell_bytes(max_cell_bytes);
    }
    if let Some(bail_on_error) = profile.bail_on_error {
        configuration_builder = configuration_builder.with_bail_on_error(bail_on_error);
    }
    if let Some(read_only) = profile.read_only {
        configuration_builder = configuration_builder.with_read_only(read_only);
    }
    if let Some(sql_only) = profile.sql_only {
        configuration_builder = configuration_builder.with_sql_only(sql_only);
    }
    if let Some(timeout) = &profile.timeout {
        let duration = parse_duration(timeout)?;
        configuration_builder = configuration_builder.with_query_timeout(Some(duration));
    }
    Ok(configuration_builder)
}

fn apply_shell_arg_overrides(
    mut configuration_builder: ConfigurationBuilder,
    shell_args: &ShellArgs,
) -> Result<ConfigurationBuilder> {
    if let Some(format) = &shell_args.format {
        configuration_builder = configuration_builder.with_results_format(format);
    }
    if let Some(header) = &shell_args.header {
        configuration_builder = configuration_builder.with_results_header(*header);
    }
    if let Some(footer) = &shell_args.footer {
        configuration_builder = configuration_builder.with_results_footer(*footer);
    }
    if let Some(timer) = &shell_args.timer {
        configuration_builder = configuration_builder.with_results_timer(*timer);
    }
    if let Some(rows) = &shell_args.rows {
        configuration_builder = configuration_builder.with_results_rows(*rows);
    }
    if let Some(changes) = &shell_args.changes {
        configuration_builder = configuration_builder.with_results_changes(*changes);
    }
    if let Some(limit) = &shell_args.limit {
        configuration_builder = configuration_builder.with_results_limit(*limit);
    }
    if let Some(max_cell_bytes) = &shell_args.max_cell_bytes {
        configuration_builder = configuration_builder.with_results_max_cell_bytes(*max_cell_bytes);
    }
    if let Some(bail) = &shell_args.bail {
        configuration_builder = configuration_builder.with_bail_on_error(*bail);
    }
    if let Some(read_only) = &shell_args.read_only {
        configuration_builder = configuration_builder.with_read_only(*read_only);
    }
    if let Some(sql_only) = &shell_args.sql_only {
        configuration_builder = configuration_builder.with_sql_only(*sql_only);
    }
    if let Some(timeout) = &shell_args.timeout {
        let duration = parse_duration(timeout)?;
        configuration_builder = configuration_builder.with_query_timeout(Some(duration));
    }
    Ok(configuration_builder)
}

fn is_highlighted_format(format: &str) -> bool {
    matches!(
        format,
        "columnar" | "html" | "json" | "jsonl" | "xml" | "yaml"
    )
}

fn should_detect_theme(
    configuration_builder: &ConfigurationBuilder,
    args: &Args,
    color: bool,
    effective_format: &str,
) -> bool {
    if !configuration_builder.detect_theme() || args.command.is_some() || !color || args.version {
        return false;
    }

    let is_non_interactive = !args.shell_args.commands.is_empty() || args.shell_args.file.is_some();
    if !is_non_interactive
        || configuration_builder.echo() != &EchoMode::Off
        || is_highlighted_format(effective_format)
    {
        return true;
    }

    if configuration_builder.sql_only() {
        return false;
    }

    if args.shell_args.file.is_some() {
        return true;
    }

    let command_identifier = configuration_builder.command_identifier();
    args.shell_args.commands.iter().any(|cmd| {
        cmd.lines()
            .any(|line| line.trim_start().starts_with(command_identifier))
    })
}

struct PreparedConfiguration {
    builder: ConfigurationBuilder,
    effective_format: String,
    agent_mode: bool,
    is_non_interactive: bool,
}

fn prepare_configuration_builder(
    mut configuration_builder: ConfigurationBuilder,
    args: &Args,
    profile: Option<&Profile>,
    detected_agent: Option<&DetectedAgent>,
    stdout_supports_color: bool,
) -> Result<PreparedConfiguration> {
    let agent_mode = resolve_agent_mode(args.agent.into(), detected_agent);
    let is_non_interactive = !args.shell_args.commands.is_empty() || args.shell_args.file.is_some();
    let color = match args.color {
        Color::Auto => !agent_mode && stdout_supports_color,
        Color::Always => true,
        Color::Never => false,
    };

    configuration_builder = configuration_builder
        .with_agent_mode(agent_mode)
        .with_color(color);

    if let Some(profile) = profile {
        configuration_builder = apply_profile_overrides(configuration_builder, profile)?;
    }
    configuration_builder = apply_shell_arg_overrides(configuration_builder, &args.shell_args)?;

    let explicit_format = args.shell_args.format.as_deref().or_else(|| {
        let profile = profile?;
        profile.format.as_deref()
    });
    let effective_format = resolve_agent_output_format(
        explicit_format,
        agent_mode,
        args.version,
        configuration_builder.results_format(),
    );
    let needs_theme_detection = should_detect_theme(
        &configuration_builder,
        args,
        color,
        effective_format.as_str(),
    );
    configuration_builder = configuration_builder.with_theme_detection(needs_theme_detection);

    Ok(PreparedConfiguration {
        builder: configuration_builder,
        effective_format,
        agent_mode,
        is_non_interactive,
    })
}

fn configure_from_args(
    configuration_builder: ConfigurationBuilder,
    args: &Args,
    profile: Option<&Profile>,
    detected_agent: Option<&DetectedAgent>,
    stdout_supports_color: bool,
) -> Result<Configuration> {
    let prepared = prepare_configuration_builder(
        configuration_builder,
        args,
        profile,
        detected_agent,
        stdout_supports_color,
    )?;

    let mut configuration = prepared.builder.build();
    configuration.results_format = prepared.effective_format;
    let explicit_bail = args.shell_args.bail.or_else(|| {
        let profile = profile?;
        profile.bail_on_error
    });
    if explicit_bail.is_none() && (prepared.agent_mode || prepared.is_non_interactive) {
        configuration.bail_on_error = true;
    }
    let explicit_footer = args.shell_args.footer.or_else(|| {
        let profile = profile?;
        profile.footer
    });
    if explicit_footer.is_none() && prepared.agent_mode {
        configuration.results_footer = false;
    }
    let explicit_max_cell_bytes = args.shell_args.max_cell_bytes.or_else(|| {
        let profile = profile?;
        profile.max_cell_bytes
    });
    if explicit_max_cell_bytes.is_none()
        && prepared.agent_mode
        && configuration.results_max_cell_bytes == 0
    {
        configuration.results_max_cell_bytes = DEFAULT_AGENT_MAX_CELL_BYTES;
    }
    Ok(configuration)
}

#[derive(Debug)]
struct BackgroundUpdateCheck<T = axoupdater::AxoUpdater> {
    result_rx: mpsc::Receiver<Result<Option<T>>>,
    cancelled: Arc<AtomicBool>,
    cancel: Arc<Notify>,
}

impl BackgroundUpdateCheck<axoupdater::AxoUpdater> {
    fn start(configuration: Configuration) -> Option<Self> {
        configuration.config_dir.as_ref()?;
        Self::start_with(
            move || should_run_update_check(&configuration),
            fetch_available_update,
        )
    }
}

impl<T: Send + 'static> BackgroundUpdateCheck<T> {
    /// Runs the weekly update check on a dedicated OS thread with its own `current_thread`
    /// Tokio runtime and thread-local progress suppression.
    ///
    /// Keeping the check (and every detached `reqwest`/`hyper`/`h2` connection task it spawns)
    /// on a single suppressed thread ensures its tracing spans can never render progress bars
    /// onto stderr during `connect()`, interactive `readline()`, or foreground SQL queries, while
    /// still allowing file logging. Dropping the guard cancels the task and shuts down the
    /// thread's runtime in the background so stalled DNS lookups never block CLI exit.
    fn start_with<Pre, Fut, F>(precheck: Pre, task: F) -> Option<Self>
    where
        Pre: FnOnce() -> Result<bool> + Send + 'static,
        Fut: Future<Output = Result<Option<T>>>,
        F: FnOnce() -> Fut + Send + 'static,
    {
        let (result_tx, result_rx) = mpsc::channel();
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel = Arc::new(Notify::new());
        let thread_cancelled = Arc::clone(&cancelled);
        let thread_cancel = Arc::clone(&cancel);

        let spawn_result = std::thread::Builder::new()
            .name("rsql-update-check".to_string())
            .spawn(move || {
                if let Some(result) =
                    Self::run_worker(&thread_cancelled, &thread_cancel, precheck, task)
                {
                    drop(result_tx.send(result));
                }
            });

        Self {
            result_rx,
            cancelled,
            cancel,
        }
        .started(spawn_result)
    }

    fn started(self, spawn_result: io::Result<std::thread::JoinHandle<()>>) -> Option<Self> {
        match spawn_result {
            Ok(_handle) => Some(self),
            Err(error) => {
                warn!("Failed to spawn update check thread: {error}");
                None
            }
        }
    }

    fn run_worker<Fut>(
        cancelled: &AtomicBool,
        cancel: &Notify,
        precheck: impl FnOnce() -> Result<bool>,
        task: impl FnOnce() -> Fut,
    ) -> Option<Result<Option<T>>>
    where
        Fut: Future<Output = Result<Option<T>>>,
    {
        let _progress_guard = rsql_core::suppress_local_progress();
        if cancelled.load(Ordering::Acquire) {
            return None;
        }
        match precheck() {
            Ok(false) => Some(Ok(None)),
            Err(error) => Some(Err(error)),
            Ok(true) if cancelled.load(Ordering::Acquire) => None,
            Ok(true) => {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build();
                Self::run_task(runtime, cancelled, cancel, task)
            }
        }
    }

    // Cancellation suppresses the channel send. A runtime failure is reported
    // just like an error returned by the update task.
    fn run_task<Fut>(
        runtime: io::Result<tokio::runtime::Runtime>,
        cancelled: &AtomicBool,
        cancel: &Notify,
        task: impl FnOnce() -> Fut,
    ) -> Option<Result<Option<T>>>
    where
        Fut: Future<Output = Result<Option<T>>>,
    {
        let runtime = match runtime {
            Ok(runtime) => runtime,
            Err(error) => return Some(Err(error.into())),
        };
        let output = runtime.block_on(async {
            let notified = cancel.notified();
            let mut notified = std::pin::pin!(notified);
            notified.as_mut().enable();
            if cancelled.load(Ordering::Acquire) {
                return None;
            }
            tokio::select! {
                biased;
                () = &mut notified => None,
                res = task() => Some(res),
            }
        });
        runtime.shutdown_background();
        output
    }
}

impl<T> BackgroundUpdateCheck<T> {
    fn try_take_ready(&self) -> Option<Result<Option<T>>> {
        match self.result_rx.try_recv() {
            Ok(result) => Some(result),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                warn!("Update check task failed");
                None
            }
        }
    }
}

impl<T> Drop for BackgroundUpdateCheck<T> {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        self.cancel.notify_one();
    }
}

async fn finish_update_check_with<T, F, Fut>(
    update_check: Option<BackgroundUpdateCheck<T>>,
    can_prompt: bool,
    apply: F,
) where
    F: FnOnce(T) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    if !can_prompt {
        drop(update_check);
        return;
    }
    // Dropping `check` right after `try_take_ready()` cancels an unfinished check immediately.
    let Some(result) = update_check.and_then(|check| check.try_take_ready()) else {
        return;
    };
    match result {
        Ok(Some(updater)) => {
            if let Err(error) = apply(updater).await {
                warn!("Failed to apply update: {error}");
            }
        }
        Ok(None) => {}
        Err(error) => {
            warn!("Failed to check for newer version: {error}");
        }
    }
}

async fn finish_update_check(
    update_check: Option<BackgroundUpdateCheck>,
    configuration: &Configuration,
    can_prompt: bool,
) {
    finish_update_check_with(update_check, can_prompt, |mut updater| async move {
        prompt_and_apply_update(&mut updater, configuration, &mut io::stderr()).await
    })
    .await;
}

fn start_interactive_session(
    args: &Args,
    configuration: &Configuration,
    full_version: &str,
    can_prompt: bool,
    output: &mut dyn Write,
) -> Result<Option<BackgroundUpdateCheck>> {
    welcome_message(configuration, full_version, output)?;
    if args.disable_update_check || !can_prompt {
        return Ok(None);
    }
    Ok(BackgroundUpdateCheck::start(configuration.clone()))
}

fn log_version_event(full_version: Option<&str>, event: &str) {
    if let Some(version) = full_version {
        info!("{version} {event}");
    }
}

pub(crate) async fn execute(
    args: Args,
    configuration: Configuration,
    mut output: Output,
) -> Result<i32> {
    if args.version {
        let version = version::full(&configuration);
        log_version_event(Some(version.as_str()), "initialized");
        writeln!(output, "{version}")?;
        log_version_event(Some(version.as_str()), "completed");
        return Ok(0);
    }

    let is_interactive = !configuration.agent_mode
        && args.shell_args.commands.is_empty()
        && args.shell_args.file.is_none();
    let full_version =
        (is_interactive || tracing::enabled!(Level::INFO)).then(|| version::full(&configuration));

    log_version_event(full_version.as_deref(), "initialized");

    let update_check_task =
        if let Some(version) = full_version.as_deref().filter(|_| is_interactive) {
            start_interactive_session(
                &args,
                &configuration,
                version,
                io::stdin().is_terminal(),
                &mut io::stderr(),
            )?
        } else {
            None
        };

    let mut shell = ShellBuilder::default()
        .with_configuration(configuration)
        .with_output(output)
        .build();
    let exit_code = shell.execute(&args.shell_args).await?;

    let can_prompt = io::stdin().is_terminal() && !shell.exited_on_readline_error;
    finish_update_check(update_check_task, &shell.configuration, can_prompt).await;

    log_version_event(full_version.as_deref(), "completed");
    Ok(exit_code)
}

fn welcome_message(
    configuration: &Configuration,
    full_version: &str,
    output: &mut dyn Write,
) -> Result<()> {
    let command_identifier = &configuration.command_identifier;
    let locale = configuration.locale.as_str();

    let banner_version = t!("banner_version", locale = locale, version = full_version);

    let mut help_command = format!(
        "{command_identifier}{help}",
        command_identifier = command_identifier,
        help = help::Command.name(locale),
    );
    let mut quit_command = format!(
        "{command_identifier}{quit}",
        command_identifier = command_identifier,
        quit = quit::Command.name(locale),
    );
    if configuration.color {
        help_command = help_command.bold().to_string();
        quit_command = quit_command.bold().to_string();
    }

    let banner_message = t!(
        "banner_message",
        locale = locale,
        help_command = help_command,
        quit_command = quit_command
    );

    writeln!(output, "{banner_version}")?;
    writeln!(output, "{banner_message}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_execute_version() -> Result<()> {
        let configuration = Configuration {
            program_name: "rsql".to_string(),
            version: "0.0.0".to_string(),
            ..Default::default()
        };
        let args = Args {
            version: true,
            ..Default::default()
        };
        let output = Output::default();

        assert_eq!(0, execute(args, configuration, output).await?);

        Ok(())
    }

    #[tokio::test]
    async fn test_execute_command() -> Result<()> {
        let configuration = Configuration::default();
        let commands = vec![".exit 42".to_string()];
        let shell_args = ShellArgs {
            commands,
            ..Default::default()
        };
        let args = Args {
            command: None,
            shell_args,
            agent: AgentFlag::No,
            color: Color::Never,
            disable_update_check: false,
            version: false,
        };
        let output = Output::default();

        assert_eq!(42, execute(args, configuration, output).await?);

        Ok(())
    }

    #[test]
    fn test_configure_from_args_agent_auto_detected() -> Result<()> {
        let args = Args::default();
        let detected = DetectedAgent::new("claude");
        let builder = ConfigurationBuilder::new("rsql", "0.0.0");
        let config = configure_from_args(builder, &args, None, Some(&detected), true)?;

        assert!(config.agent_mode);
        assert_eq!(config.results_format, "json");
        assert!(!config.color);
        assert!(!config.results_footer);
        assert!(config.bail_on_error);
        assert_eq!(config.results_max_cell_bytes, DEFAULT_AGENT_MAX_CELL_BYTES);
        Ok(())
    }

    #[test]
    fn test_configure_from_args_agent_auto_not_detected() -> Result<()> {
        let args = Args::default();
        let builder = ConfigurationBuilder::new("rsql", "0.0.0");
        let config = configure_from_args(builder, &args, None, None, true)?;

        assert!(!config.agent_mode);
        assert_eq!(config.results_format, "psql");
        assert!(config.color);
        assert!(config.results_footer);
        assert!(!config.bail_on_error);
        assert_eq!(config.results_max_cell_bytes, 0);
        Ok(())
    }

    #[test]
    fn test_configure_from_args_agent_yes_and_no_overrides() -> Result<()> {
        let yes_args = Args {
            agent: AgentFlag::Yes,
            ..Default::default()
        };
        let config = configure_from_args(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &yes_args,
            None,
            None,
            true,
        )?;
        assert!(config.agent_mode);
        assert_eq!(config.results_format, "json");
        assert!(!config.color);
        assert!(!config.results_footer);
        assert!(config.bail_on_error);

        let detected = DetectedAgent::new("codex");
        let no_args = Args {
            agent: AgentFlag::No,
            ..Default::default()
        };
        let config = configure_from_args(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &no_args,
            None,
            Some(&detected),
            true,
        )?;
        assert!(!config.agent_mode);
        assert_eq!(config.results_format, "psql");
        assert!(config.color);
        assert!(config.results_footer);
        assert!(!config.bail_on_error);
        Ok(())
    }

    #[test]
    fn test_configure_from_args_explicit_format_and_color_override_agent() -> Result<()> {
        let detected = DetectedAgent::new("cursor");
        let args = Args {
            shell_args: ShellArgs {
                format: Some("csv".to_string()),
                footer: Some(true),
                max_cell_bytes: Some(0),
                ..Default::default()
            },
            agent: AgentFlag::Auto,
            color: Color::Always,
            ..Default::default()
        };
        let config = configure_from_args(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &args,
            None,
            Some(&detected),
            false,
        )?;
        assert!(config.agent_mode);
        assert_eq!(config.results_format, "csv");
        assert!(config.color);
        assert!(config.results_footer);
        assert_eq!(config.results_max_cell_bytes, 0);
        Ok(())
    }

    #[test]
    fn test_configure_from_args_version_keeps_non_json_default() -> Result<()> {
        let detected = DetectedAgent::new("gemini");
        let args = Args {
            version: true,
            ..Default::default()
        };
        let config = configure_from_args(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &args,
            None,
            Some(&detected),
            true,
        )?;
        assert!(config.agent_mode);
        assert_eq!(config.results_format, "psql");
        Ok(())
    }

    #[test]
    fn test_configure_from_args_guardrails_and_non_interactive_bail() -> Result<()> {
        let args = Args {
            shell_args: ShellArgs {
                read_only: Some(true),
                sql_only: Some(true),
                timeout: Some("15s".to_string()),
                max_cell_bytes: Some(256),
                commands: vec!["SELECT 1".to_string()],
                ..Default::default()
            },
            agent: AgentFlag::No,
            ..Default::default()
        };
        let config = configure_from_args(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &args,
            None,
            None,
            true,
        )?;
        assert!(config.read_only);
        assert!(config.sql_only);
        assert_eq!(
            config.query_timeout,
            Some(std::time::Duration::from_secs(15))
        );
        assert_eq!(config.results_max_cell_bytes, 256);
        assert!(config.bail_on_error);

        let no_bail_args = Args {
            shell_args: ShellArgs {
                bail: Some(false),
                commands: vec!["SELECT 1".to_string()],
                ..Default::default()
            },
            agent: AgentFlag::No,
            ..Default::default()
        };
        let config = configure_from_args(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &no_bail_args,
            None,
            None,
            true,
        )?;
        assert!(!config.bail_on_error);
        Ok(())
    }

    #[test]
    fn test_configure_with_profile_resolves_keystore_secret_and_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = rsql_core::MemoryKeystore::new();
        store.save(
            "analytics_ro",
            Profile {
                url: "postgresql://ro:s3cr3t@db.local:5432/bi".to_string(),
                format: Some("columnar".to_string()),
                read_only: Some(true),
                sql_only: Some(true),
                limit: Some(200),
                timeout: Some("20s".to_string()),
                ..Default::default()
            },
            None,
            &keystore,
        )?;

        let mut args = Args {
            shell_args: ShellArgs {
                profile: Some("analytics_ro".to_string()),
                limit: Some(50),
                ..Default::default()
            },
            agent: AgentFlag::No,
            ..Default::default()
        };
        let builder = ConfigurationBuilder::new("rsql", "0.0.0").with_config_dir(dir.path());
        let config = configure_with_profile(builder, &mut args, None, true, &keystore)?;

        assert_eq!(
            args.shell_args.url,
            "postgresql://ro:s3cr3t@db.local:5432/bi"
        );
        assert_eq!(config.results_format, "columnar");
        assert!(config.read_only);
        assert!(config.sql_only);
        assert_eq!(config.results_limit, 50);
        assert_eq!(
            config.query_timeout,
            Some(std::time::Duration::from_secs(20))
        );
        Ok(())
    }

    #[test]
    fn test_clap_parses_profile_subcommand_and_sql_commands() -> Result<()> {
        let parsed_sql = Args::try_parse_from(["rsql", "--profile", "prod", "--", "SELECT 1"])?;
        assert!(parsed_sql.command.is_none());
        assert_eq!(parsed_sql.shell_args.profile.as_deref(), Some("prod"));
        assert_eq!(parsed_sql.shell_args.commands, vec!["SELECT 1"]);

        let parsed_subcmd = Args::try_parse_from(["rsql", "profile", "list"])?;
        assert!(matches!(
            parsed_subcmd.command,
            Some(Command::Profile(ProfileArgs {
                action: profile::ProfileAction::List
            }))
        ));
        Ok(())
    }

    #[test]
    fn test_welcome_message() -> Result<()> {
        let configuration = Configuration {
            program_name: "rsql".to_string(),
            version: "0.0.0".to_string(),
            locale: "en".to_string(),
            color: true,
            command_identifier: ".".to_string(),
            ..Default::default()
        };
        let mut output = Vec::new();
        let full_version = version::full(&configuration);
        welcome_message(&configuration, full_version.as_str(), &mut output)?;

        let command_output = String::from_utf8(output)?;
        assert!(command_output.starts_with("rsql/0.0.0"));
        assert!(command_output.contains(".help"));
        assert!(command_output.contains(".quit"));
        Ok(())
    }

    #[test]
    fn test_profile_and_shell_arg_overrides_and_welcome_no_color() {
        let builder = ConfigurationBuilder::new("rsql", "0.0.0").with_results_limit(42);
        let config = apply_profile_overrides(builder, &Profile::default())
            .expect("empty profile")
            .build();
        assert_eq!(config.results_limit, 42);
        let dir = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = rsql_core::MemoryKeystore::new();
        store
            .save(
                "full",
                Profile {
                    url: "sqlite://".to_string(),
                    format: Some("csv".to_string()),
                    header: Some(false),
                    footer: Some(false),
                    limit: Some(123),
                    max_cell_bytes: Some(512),
                    bail_on_error: Some(true),
                    read_only: Some(true),
                    sql_only: Some(true),
                    timeout: Some("10s".to_string()),
                    ..Default::default()
                },
                None,
                &keystore,
            )
            .unwrap();

        let mut args = Args {
            shell_args: ShellArgs {
                profile: Some("full".to_string()),
                header: Some(true),
                timer: Some(false),
                rows: Some(false),
                changes: Some(false),
                ..Default::default()
            },
            agent: AgentFlag::No,
            color: Color::Never,
            ..Default::default()
        };
        let cfg = configure_with_profile(
            ConfigurationBuilder::new("rsql", "0.0.0").with_config_dir(dir.path()),
            &mut args,
            None,
            true,
            &keystore,
        )
        .unwrap();
        assert_eq!(cfg.results_format, "csv");
        assert!(cfg.results_header);
        assert!(!cfg.results_footer);
        assert!(!cfg.results_timer);
        assert!(!cfg.results_rows);
        assert!(!cfg.results_changes);
        assert_eq!(cfg.results_limit, 123);
        assert_eq!(cfg.results_max_cell_bytes, 512);
        assert!(cfg.bail_on_error);
        assert!(cfg.read_only);
        assert!(cfg.sql_only);

        // Missing profile returns error
        let mut missing_args = Args {
            shell_args: ShellArgs {
                profile: Some("does_not_exist".to_string()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(
            configure_with_profile(
                ConfigurationBuilder::new("rsql", "0.0.0").with_config_dir(dir.path()),
                &mut missing_args,
                None,
                true,
                &keystore,
            )
            .is_err()
        );

        // Welcome message with color=false
        let welcome_cfg = Configuration {
            program_name: "rsql".to_string(),
            version: "0.0.0".to_string(),
            locale: "en".to_string(),
            color: false,
            command_identifier: ".".to_string(),
            ..Default::default()
        };
        let mut out = Vec::new();
        let full_version = version::full(&welcome_cfg);
        welcome_message(&welcome_cfg, full_version.as_str(), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(".help"));
    }

    #[test]
    fn test_finish_exit_codes_and_error_output() {
        let mut stderr = Vec::new();
        assert_eq!(finish(Ok(0), &mut stderr), 0);
        assert_eq!(String::from_utf8(stderr).unwrap(), "");

        let mut stderr = Vec::new();
        assert_eq!(
            finish(Err(Error::Message("boom".to_string())), &mut stderr),
            1
        );
        assert_eq!(String::from_utf8(stderr).unwrap(), "Error: boom\n");
    }

    #[test]
    fn test_is_highlighted_format() {
        for fmt in ["columnar", "html", "json", "jsonl", "xml", "yaml"] {
            assert!(is_highlighted_format(fmt));
        }
        for fmt in [
            "psql", "ascii", "csv", "tsv", "markdown", "plain", "unicode",
        ] {
            assert!(!is_highlighted_format(fmt));
        }
    }

    #[test]
    fn test_run_version_and_profile_list() -> Result<()> {
        assert_eq!(profile_directory(None), env::current_dir()?);
        let version_args = Args {
            version: true,
            ..Default::default()
        };
        assert_eq!(run(version_args)?, 0);

        let profile_args = Args {
            command: Some(Command::Profile(ProfileArgs {
                action: profile::ProfileAction::List,
            })),
            ..Default::default()
        };
        assert_eq!(run(profile_args)?, 0);

        let command_args = Args {
            shell_args: ShellArgs {
                url: "rusqlite://".to_string(),
                commands: vec!["SELECT 1".to_string()],
                ..Default::default()
            },
            disable_update_check: true,
            ..Default::default()
        };
        assert_eq!(run(command_args)?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_start_interactive_session() -> Result<()> {
        let configuration = Configuration {
            program_name: "rsql".to_string(),
            version: "0.0.0".to_string(),
            locale: "en".to_string(),
            color: false,
            command_identifier: ".".to_string(),
            config_dir: None,
            ..Default::default()
        };
        let full_version = version::full(&configuration);

        let mut out = Vec::new();
        let disabled_args = Args {
            disable_update_check: true,
            ..Default::default()
        };
        assert!(
            start_interactive_session(
                &disabled_args,
                &configuration,
                &full_version,
                true,
                &mut out,
            )?
            .is_none()
        );
        assert!(String::from_utf8(out)?.contains(".help"));

        // Non-terminal stdin skips starting update check
        let mut out = Vec::new();
        let enabled_args = Args::default();
        assert!(
            start_interactive_session(
                &enabled_args,
                &configuration,
                &full_version,
                false,
                &mut out,
            )?
            .is_none()
        );

        // Missing config_dir returns None from BackgroundUpdateCheck::start
        let mut out = Vec::new();
        assert!(
            start_interactive_session(
                &enabled_args,
                &configuration,
                &full_version,
                true,
                &mut out,
            )?
            .is_none()
        );

        // With a configured dir, start_interactive_session spawns BackgroundUpdateCheck
        let temp_dir = tempfile::tempdir()?;
        let with_dir_config = Configuration {
            config_dir: Some(temp_dir.path().to_path_buf()),
            ..configuration.clone()
        };
        let mut out = Vec::new();
        let started = start_interactive_session(
            &enabled_args,
            &with_dir_config,
            &full_version,
            true,
            &mut out,
        )?;
        assert!(started.is_some());
        drop(started);

        // Interactive execute with invalid URL exercises start_interactive_session in execute
        let interactive_err = execute(
            Args {
                shell_args: ShellArgs {
                    url: "nonexistent-driver://".to_string(),
                    ..Default::default()
                },
                disable_update_check: true,
                ..Default::default()
            },
            configuration,
            Output::default(),
        )
        .await;
        assert!(interactive_err.is_err());
        Ok(())
    }

    async fn noop_apply((): ()) -> Result<()> {
        Ok(())
    }

    async fn finish_with_prompt_spy<T>(
        check: BackgroundUpdateCheck<T>,
        can_prompt: bool,
    ) -> Option<T> {
        let mut received = None;
        finish_update_check_with(Some(check), can_prompt, |updater| {
            received = Some(updater);
            async { Ok(()) }
        })
        .await;
        received
    }

    fn start_with_task_spy(
        precheck: impl FnOnce() -> Result<bool> + Send + 'static,
    ) -> (
        BackgroundUpdateCheck<u32>,
        Arc<AtomicBool>,
        mpsc::Receiver<()>,
    ) {
        let task_called = Arc::new(AtomicBool::new(false));
        let task_called_clone = Arc::clone(&task_called);
        let (exited_tx, exited_rx) = mpsc::channel::<()>();
        let check = BackgroundUpdateCheck::<u32>::start_with(precheck, move || async move {
            task_called_clone.store(true, Ordering::Release);
            drop(exited_tx);
            Ok(Some(1))
        })
        .expect("background check should spawn");
        (check, task_called, exited_rx)
    }

    fn wait_for_ready<T>(check: &BackgroundUpdateCheck<T>) -> Result<Option<T>> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Some(res) = check.try_take_ready() {
                return res;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for background update check result"
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    #[tokio::test]
    async fn test_finish_update_check_branches() {
        let ready_check = |result: Result<Option<()>>| {
            let (tx, rx) = mpsc::channel();
            tx.send(result).expect("channel open");
            BackgroundUpdateCheck {
                result_rx: rx,
                cancelled: Arc::new(AtomicBool::new(false)),
                cancel: Arc::new(Notify::new()),
            }
        };

        // Only exercise the real prompt when stdin cannot block on an interactive response.
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(Some(axoupdater::AxoUpdater::new_for("rsql_cli"))))
            .expect("channel open");
        let updater_check = BackgroundUpdateCheck {
            result_rx: rx,
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(Notify::new()),
        };
        finish_update_check(
            Some(updater_check),
            &Configuration::default(),
            !io::stdin().is_terminal(),
        )
        .await;

        // finish_update_check_with branches
        finish_update_check_with::<(), _, _>(None, true, noop_apply).await;

        let (_tx_pending, rx_pending) = mpsc::channel::<Result<Option<()>>>();
        let pending_check = BackgroundUpdateCheck {
            result_rx: rx_pending,
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(Notify::new()),
        };
        finish_update_check_with(Some(pending_check), true, noop_apply).await;

        finish_update_check_with(Some(ready_check(Ok(Some(())))), true, noop_apply).await;

        assert_eq!(
            finish_with_prompt_spy(ready_check(Ok(Some(()))), true).await,
            Some(())
        );

        finish_update_check_with(Some(ready_check(Ok(Some(())))), true, |()| async {
            Err(Error::Message("apply failed".to_string()))
        })
        .await;

        finish_update_check_with(Some(ready_check(Ok(None))), true, noop_apply).await;

        finish_update_check_with(
            Some(ready_check(Err(Error::Message("check failed".to_string())))),
            true,
            noop_apply,
        )
        .await;

        // Disconnected sender (e.g. panicked background thread) is handled cleanly.
        let (tx_disconnected, rx_disconnected) = mpsc::channel::<Result<Option<()>>>();
        drop(tx_disconnected);
        let disconnected_check = BackgroundUpdateCheck {
            result_rx: rx_disconnected,
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(Notify::new()),
        };
        finish_update_check_with(Some(disconnected_check), true, noop_apply).await;
    }

    #[test]
    fn test_profile_keeps_theme_detection_disabled() -> Result<()> {
        let mut parsed = Args::try_parse_from(["rsql", "--agent", "no", "profile", "list"])?;
        assert!(parsed.command.is_some());

        // Even before `args.command.take()`, `profile` disables theme detection.
        let prepared_with_cmd = prepare_configuration_builder(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &parsed,
            None,
            None,
            true,
        )?;
        assert!(!prepared_with_cmd.builder.detect_theme());

        // Matches `run()` after `args.command.take()` with `.with_theme_detection(false)`.
        let _command = parsed.command.take();
        let prepared_after_take = prepare_configuration_builder(
            ConfigurationBuilder::new("rsql", "0.0.0").with_theme_detection(false),
            &parsed,
            None,
            None,
            true,
        )?;
        assert!(!prepared_after_take.builder.detect_theme());
        Ok(())
    }

    #[test]
    fn test_theme_detection_for_file_scripts_and_multiline_commands() -> Result<()> {
        let mut script = tempfile::NamedTempFile::new()?;
        writeln!(script, ".format json\nSELECT 1;")?;
        let script_path = script.path().to_string_lossy().to_string();

        // `-f script.sql` with default format and dot-commands enabled requires theme detection.
        let file_args = Args::try_parse_from(["rsql", "--agent", "no", "-f", &script_path])?;
        let prepared_file = prepare_configuration_builder(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &file_args,
            None,
            None,
            true,
        )?;
        assert!(prepared_file.builder.detect_theme());

        // `-f script.sql --sql-only` with default `psql` format skips theme detection.
        let file_sql_only = Args::try_parse_from([
            "rsql",
            "--agent",
            "no",
            "--sql-only",
            "true",
            "-f",
            &script_path,
        ])?;
        let prepared_file_sql_only = prepare_configuration_builder(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &file_sql_only,
            None,
            None,
            true,
        )?;
        assert!(!prepared_file_sql_only.builder.detect_theme());

        // `-f script.sql --sql-only` with a highlighted format still runs theme detection.
        let file_sql_only_json = Args::try_parse_from([
            "rsql",
            "--agent",
            "no",
            "--sql-only",
            "true",
            "--format",
            "json",
            "-f",
            &script_path,
        ])?;
        let prepared_file_json = prepare_configuration_builder(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &file_sql_only_json,
            None,
            None,
            true,
        )?;
        assert!(prepared_file_json.builder.detect_theme());

        // Multi-line `--` argument with a dot-command on a later line requires theme detection.
        let multiline_args = Args::try_parse_from([
            "rsql",
            "--agent",
            "no",
            "--",
            "SELECT 1;\n  .format json\nSELECT 2;",
        ])?;
        let prepared_multiline = prepare_configuration_builder(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &multiline_args,
            None,
            None,
            true,
        )?;
        assert!(prepared_multiline.builder.detect_theme());

        // Custom command identifier on a later line requires theme detection.
        let custom_id_args =
            Args::try_parse_from(["rsql", "--agent", "no", "--", "SELECT 1;\n\\schema"])?;
        let prepared_custom_id = prepare_configuration_builder(
            ConfigurationBuilder::new("rsql", "0.0.0").with_command_identifier("\\"),
            &custom_id_args,
            None,
            None,
            true,
        )?;
        assert!(prepared_custom_id.builder.detect_theme());

        // Multi-line `--` argument with `--sql-only` disables dot-commands and skips detection.
        let multiline_sql_only = Args::try_parse_from([
            "rsql",
            "--agent",
            "no",
            "--sql-only",
            "true",
            "--",
            "SELECT 1;\n.format json\nSELECT 2;",
        ])?;
        let prepared_multiline_sql_only = prepare_configuration_builder(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &multiline_sql_only,
            None,
            None,
            true,
        )?;
        assert!(!prepared_multiline_sql_only.builder.detect_theme());

        // Plain non-interactive SQL skips theme detection.
        let plain_sql_args = Args::try_parse_from(["rsql", "--agent", "no", "--", "SELECT 1"])?;
        let prepared_plain_sql = prepare_configuration_builder(
            ConfigurationBuilder::new("rsql", "0.0.0"),
            &plain_sql_args,
            None,
            None,
            true,
        )?;
        assert!(!prepared_plain_sql.builder.detect_theme());

        Ok(())
    }

    #[test]
    fn test_background_update_check_suppresses_progress_including_spawned_tasks() {
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let check = BackgroundUpdateCheck::start_with(
            || Ok(true),
            move || async move {
                let direct_suppressed = rsql_core::is_progress_suppressed();
                let spawned_suppressed = tokio::spawn(async {
                    let _span = tracing::debug_span!(parent: None, "Connection").entered();
                    rsql_core::is_progress_suppressed()
                })
                .await
                .expect("spawned task must not panic");
                done_tx
                    .send((direct_suppressed, spawned_suppressed))
                    .expect("receiver must be alive");
                Ok(Some(42u32))
            },
        )
        .expect("background update check should spawn");

        let (direct_suppressed, spawned_suppressed) = done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("background update check should complete");
        assert!(direct_suppressed);
        assert!(spawned_suppressed);
        assert!(!rsql_core::is_progress_suppressed());

        let ready = wait_for_ready(&check);
        assert_eq!(ready.unwrap(), Some(42u32));
    }

    #[tokio::test]
    async fn test_background_update_check_cancels_and_does_not_block_on_blocking_lookup() {
        struct NotifyOnDrop(mpsc::SyncSender<()>);
        impl Drop for NotifyOnDrop {
            fn drop(&mut self) {
                let _sent = self.0.send(());
            }
        }

        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (cancelled_tx, cancelled_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);

        let check = BackgroundUpdateCheck::<axoupdater::AxoUpdater>::start_with(
            || Ok(true),
            move || async move {
                let _drop_signal = NotifyOnDrop(cancelled_tx);
                let _blocking = tokio::task::spawn_blocking(move || {
                    let _sent = started_tx.send(());
                    let _released = release_rx.recv_timeout(std::time::Duration::from_secs(30));
                });
                std::future::pending::<Result<Option<axoupdater::AxoUpdater>>>().await
            },
        )
        .expect("background update check should spawn");

        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("blocking task should start");

        let start = std::time::Instant::now();
        finish_update_check(Some(check), &Configuration::default(), true).await;
        assert!(
            start.elapsed() < std::time::Duration::from_secs(2),
            "unfinished update check must not delay exit"
        );
        cancelled_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("dropping BackgroundUpdateCheck must cancel the in-flight async task");
        // Release the simulated stalled DNS lookup thread once exit non-blocking is verified.
        drop(release_tx);
    }

    #[tokio::test]
    async fn test_finish_update_check_skips_prompt_when_cannot_prompt() {
        struct NotifyOnDrop(mpsc::SyncSender<()>);
        impl Drop for NotifyOnDrop {
            fn drop(&mut self) {
                let _sent = self.0.send(());
            }
        }

        let ready_check = |value: u32| {
            let (tx, rx) = mpsc::channel();
            tx.send(Ok(Some(value))).expect("channel open");
            BackgroundUpdateCheck {
                result_rx: rx,
                cancelled: Arc::new(AtomicBool::new(false)),
                cancel: Arc::new(Notify::new()),
            }
        };

        // Even when an update is already available, prompting is skipped when `can_prompt` is false.
        assert_eq!(
            finish_with_prompt_spy(ready_check(7), false).await,
            None,
            "must not prompt when stdin is not a terminal or REPL exited on readline error"
        );

        // When prompting is permitted and an update is ready, the prompt runs with the updater.
        assert_eq!(finish_with_prompt_spy(ready_check(9), true).await, Some(9));

        // When `can_prompt` is false and a check is still in flight, it is cancelled immediately.
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (cancelled_tx, cancelled_rx) = mpsc::sync_channel(1);
        let pending_check = BackgroundUpdateCheck::<u32>::start_with(
            || Ok(true),
            move || async move {
                let _drop_signal = NotifyOnDrop(cancelled_tx);
                let _sent = started_tx.send(());
                std::future::pending::<Result<Option<u32>>>().await
            },
        )
        .expect("background check should spawn");
        started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("pending check should start");
        assert_eq!(finish_with_prompt_spy(pending_check, false).await, None);
        cancelled_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("skipping prompt must still cancel an in-flight background check");
    }

    #[test]
    fn test_background_update_check_skips_when_not_due_or_missing_config_dir() {
        assert!(
            BackgroundUpdateCheck::start(Configuration {
                config_dir: None,
                ..Default::default()
            })
            .is_none()
        );

        // Recent `last_update_check` timestamp causes `BackgroundUpdateCheck::start` to skip cleanly.
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let recent = chrono::Utc::now().to_rfc3339();
        std::fs::write(temp_dir.path().join("last_update_check"), recent).expect("write timestamp");
        let started_recent = BackgroundUpdateCheck::start(Configuration {
            config_dir: Some(temp_dir.path().to_path_buf()),
            ..Default::default()
        })
        .expect("background check should spawn");
        assert!(wait_for_ready(&started_recent).unwrap().is_none());

        // Precheck error propagates cleanly without running the update task.
        let (error_check, error_task_called, error_exited_rx) =
            start_with_task_spy(|| Err(Error::Message("precheck failed".to_string())));
        assert!(wait_for_ready(&error_check).is_err());
        assert_eq!(
            error_exited_rx.recv_timeout(std::time::Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(!error_task_called.load(Ordering::Acquire));

        // Precheck returning Ok(false) skips the update task.
        let (not_due_check, not_due_task_called, not_due_exited_rx) =
            start_with_task_spy(|| Ok(false));
        assert_eq!(wait_for_ready(&not_due_check).unwrap(), None);
        assert_eq!(
            not_due_exited_rx.recv_timeout(std::time::Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(!not_due_task_called.load(Ordering::Acquire));

        // Dropping while precheck is in flight cancels before starting the async runtime.
        let (precheck_started_tx, precheck_started_rx) = mpsc::sync_channel(1);
        let (precheck_release_tx, precheck_release_rx) = mpsc::sync_channel::<()>(1);
        let (cancelled_during_precheck, cancelled_task_called, cancelled_exited_rx) =
            start_with_task_spy(move || {
                let _sent = precheck_started_tx.send(());
                let _released = precheck_release_rx.recv_timeout(std::time::Duration::from_secs(2));
                Ok(true)
            });
        precheck_started_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("precheck should start");
        drop(cancelled_during_precheck);
        drop(precheck_release_tx);
        assert_eq!(
            cancelled_exited_rx.recv_timeout(std::time::Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected),
            "background thread should exit promptly after post-precheck cancellation"
        );
        assert!(!cancelled_task_called.load(Ordering::Acquire));

        // Precheck returning Ok(true) executes the update task and returns its result.
        let (due_check, due_task_called, due_exited_rx) = start_with_task_spy(|| Ok(true));
        assert_eq!(wait_for_ready(&due_check).unwrap(), Some(1));
        assert_eq!(
            due_exited_rx.recv_timeout(std::time::Duration::from_secs(2)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(due_task_called.load(Ordering::Acquire));
    }

    #[test]
    fn update_check_handles_startup_failures_and_early_cancellation() {
        let (_, result_rx) = mpsc::channel();
        let check = BackgroundUpdateCheck::<()> {
            result_rx,
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(Notify::new()),
        };
        let cancelled = Arc::clone(&check.cancelled);
        let cancel = Arc::clone(&check.cancel);
        assert!(
            check
                .started(Err(io::Error::other("thread unavailable")))
                .is_none()
        );
        assert!(cancelled.load(Ordering::Acquire));

        let prechecks = std::cell::Cell::new(0);
        let precheck = || {
            prechecks.set(prechecks.get() + 1);
            Ok(true)
        };
        let calls = std::cell::Cell::new(0);
        let task = || {
            calls.set(calls.get() + 1);
            std::future::ready(Ok(Some(())))
        };
        let stopped = BackgroundUpdateCheck::<()>::run_worker(&cancelled, &cancel, precheck, task);
        assert!(stopped.is_none());
        assert_eq!(prechecks.get(), 0);
        let runtime = tokio::runtime::Builder::new_current_thread().build();
        let result = BackgroundUpdateCheck::<()>::run_task(runtime, &cancelled, &cancel, task);
        assert!(result.is_none());

        let active = AtomicBool::new(false);
        let failed = BackgroundUpdateCheck::<()>::run_task(
            Err(io::Error::other("runtime unavailable")),
            &active,
            &Notify::new(),
            task,
        );
        let error = failed
            .expect("reported startup failure")
            .expect_err("runtime failed");
        assert!(error.to_string().contains("runtime unavailable"));
        assert_eq!(calls.get(), 0);
        let ready =
            BackgroundUpdateCheck::<()>::run_worker(&active, &Notify::new(), precheck, task);
        assert_eq!(prechecks.get(), 1);
        assert!(matches!(ready, Some(Ok(Some(())))));
        assert_eq!(calls.get(), 1);
    }
}

#[cfg(test)]
#[test]
fn translations_support_namespaced_extensions_and_fallbacks() {
    static EXTENSION: std::sync::LazyLock<rust_i18n::SimpleBackend> =
        std::sync::LazyLock::new(|| {
            let mut backend = rust_i18n::SimpleBackend::new();
            backend.add_translations(
                "en".into(),
                std::collections::HashMap::from([("extra.test_message".into(), "Example".into())]),
            );
            backend
        });
    _rust_i18n_extend(&*EXTENSION, "extra");
    assert_eq!(_rust_i18n_translate("en-US", "test_message"), "Example");
    assert_eq!(_rust_i18n_translate("xx", "test_message"), "Example");
    assert!(_rust_i18n_try_translate("en", "banner_version").is_some());
    assert_eq!(_rust_i18n_translate("xx", "unknown_key"), "xx.unknown_key");
    assert!(
        _rust_i18n_available_locales()
            .iter()
            .any(|locale| locale == "en")
    );
}
