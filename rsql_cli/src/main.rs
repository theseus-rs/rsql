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
use crate::update::check_for_newer_version;
use clap::{Parser, Subcommand, ValueEnum};
use colored::Colorize;
use rsql_core::{
    AgentMode, Configuration, ConfigurationBuilder, DetectedAgent, OsKeystore, Profile,
    ProfileStore, SecretStore, detect_agent, parse_duration, resolve_agent_mode,
    resolve_agent_output_format,
};
use rsql_repl::commands::{ShellCommand, help, quit};
use rsql_repl::shell::{ShellArgs, ShellBuilder};
use rsql_repl::writers::{Output, StdoutWriter};
use rust_i18n::t;
use serde::Serialize;
use std::{env, io};
use supports_color::Stream;
use tracing::{info, warn};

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

fn finish(result: Result<i32>, stderr: &mut dyn io::Write) -> i32 {
    match result {
        Ok(exit_code) => exit_code,
        Err(error) => {
            drop(writeln!(stderr, "Error: {error}"));
            1
        }
    }
}

#[tokio::main]
async fn main() {
    drop(dotenvy::dotenv());
    std::process::exit(finish(run(Args::parse()).await, &mut io::stderr()));
}

async fn run(mut args: Args) -> Result<i32> {
    let program_name = "rsql";
    let version = env!("CARGO_PKG_VERSION");
    let detected_agent = detect_agent();
    let configuration_builder = ConfigurationBuilder::new(program_name, version).with_config();
    let stdout_supports_color = supports_color::on(Stream::Stdout).is_some();

    if let Some(Command::Profile(profile_args)) = args.command.take() {
        let configuration = configure_from_args(
            configuration_builder,
            &args,
            None,
            detected_agent.as_ref(),
            stdout_supports_color,
        )?;
        let config_dir = configuration
            .config_dir
            .clone()
            .unwrap_or_else(|| env::current_dir().unwrap_or_default());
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

    execute(args, configuration, output).await
}

fn configure_with_profile(
    configuration_builder: ConfigurationBuilder,
    args: &mut Args,
    detected_agent: Option<&DetectedAgent>,
    stdout_supports_color: bool,
    keystore: &dyn SecretStore,
) -> Result<Configuration> {
    let base_config = configuration_builder.clone().build();
    let profile = if let Some(profile_name) = args.shell_args.profile.clone() {
        let config_dir = base_config
            .config_dir
            .clone()
            .unwrap_or_else(|| env::current_dir().unwrap_or_default());
        let store = ProfileStore::new(config_dir, &base_config.program_name);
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

fn configure_from_args(
    mut configuration_builder: ConfigurationBuilder,
    args: &Args,
    profile: Option<&Profile>,
    detected_agent: Option<&DetectedAgent>,
    stdout_supports_color: bool,
) -> Result<Configuration> {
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

    let mut configuration = configuration_builder.build();
    let explicit_format = args.shell_args.format.as_deref().or_else(|| {
        let profile = profile?;
        profile.format.as_deref()
    });
    configuration.results_format = resolve_agent_output_format(
        explicit_format,
        agent_mode,
        args.version,
        &configuration.results_format,
    );
    let explicit_bail = args.shell_args.bail.or_else(|| {
        let profile = profile?;
        profile.bail_on_error
    });
    if explicit_bail.is_none() && (agent_mode || is_non_interactive) {
        configuration.bail_on_error = true;
    }
    let explicit_footer = args.shell_args.footer.or_else(|| {
        let profile = profile?;
        profile.footer
    });
    if explicit_footer.is_none() && agent_mode {
        configuration.results_footer = false;
    }
    let explicit_max_cell_bytes = args.shell_args.max_cell_bytes.or_else(|| {
        let profile = profile?;
        profile.max_cell_bytes
    });
    if explicit_max_cell_bytes.is_none() && agent_mode && configuration.results_max_cell_bytes == 0
    {
        configuration.results_max_cell_bytes = DEFAULT_AGENT_MAX_CELL_BYTES;
    }
    Ok(configuration)
}

pub(crate) async fn execute(
    args: Args,
    configuration: Configuration,
    mut output: Output,
) -> Result<i32> {
    let version = version::full(&configuration);

    info!("{version} initialized");

    let exit_code = if args.version {
        writeln!(output, "{version}")?;
        0
    } else {
        if !configuration.agent_mode
            && args.shell_args.commands.is_empty()
            && args.shell_args.file.is_none()
        {
            welcome_message(&args, &configuration, &mut io::stderr()).await?;
        }

        let mut shell = ShellBuilder::default()
            .with_configuration(configuration)
            .with_output(output)
            .build();
        shell.execute(&args.shell_args).await?
    };

    info!("{version} completed");
    Ok(exit_code)
}

async fn welcome_message(
    args: &Args,
    configuration: &Configuration,
    output: &mut dyn io::Write,
) -> Result<()> {
    let command_identifier = &configuration.command_identifier;
    let locale = configuration.locale.as_str();

    let banner_version = t!(
        "banner_version",
        locale = locale,
        version = version::full(configuration)
    );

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
    if !args.disable_update_check {
        match check_for_newer_version(configuration, output).await {
            Ok(()) => {}
            Err(error) => {
                warn!("Failed to check for newer version: {error}");
            }
        }
    }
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

    #[tokio::test]
    async fn test_welcome_message() -> Result<()> {
        let args = Args::default();
        let configuration = Configuration {
            program_name: "rsql".to_string(),
            version: "0.0.0".to_string(),
            locale: "en".to_string(),
            color: true,
            command_identifier: ".".to_string(),
            ..Default::default()
        };
        let mut output = Vec::new();
        welcome_message(&args, &configuration, &mut output).await?;

        let command_output = String::from_utf8(output).unwrap();
        assert!(command_output.starts_with("rsql/0.0.0"));
        assert!(command_output.contains(".help"));
        assert!(command_output.contains(".quit"));
        Ok(())
    }

    #[tokio::test]
    async fn test_profile_and_shell_arg_overrides_and_welcome_no_color() {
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

        // Welcome message with color=false and disable_update_check=true
        let welcome_args = Args {
            disable_update_check: true,
            ..Default::default()
        };
        let welcome_cfg = Configuration {
            program_name: "rsql".to_string(),
            version: "0.0.0".to_string(),
            locale: "en".to_string(),
            color: false,
            command_identifier: ".".to_string(),
            ..Default::default()
        };
        let mut out = Vec::new();
        welcome_message(&welcome_args, &welcome_cfg, &mut out)
            .await
            .unwrap();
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

    #[tokio::test]
    async fn test_run_version_and_profile_list() -> Result<()> {
        let version_args = Args {
            version: true,
            ..Default::default()
        };
        assert_eq!(run(version_args).await?, 0);

        let profile_args = Args {
            command: Some(Command::Profile(ProfileArgs {
                action: profile::ProfileAction::List,
            })),
            ..Default::default()
        };
        assert_eq!(run(profile_args).await?, 0);
        Ok(())
    }
}
