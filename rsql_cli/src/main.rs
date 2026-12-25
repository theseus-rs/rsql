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

mod update;
mod version;

use crate::update::check_for_newer_version;
use anyhow::Result;
use clap::{Parser, ValueEnum};
use colored::Colorize;
use rsql_core::{
    AgentMode, Configuration, ConfigurationBuilder, DetectedAgent, detect_agent, parse_duration,
    resolve_agent_mode, resolve_agent_output_format,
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

#[derive(Debug, Default, Parser)]
#[command(about = "A command-line SQL interface for databases, files, and cloud data sources.")]
#[expect(
    clippy::struct_field_names,
    reason = "matches clap CLI argument naming"
)]
pub(crate) struct Args {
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

#[tokio::main]
async fn main() -> Result<()> {
    drop(dotenvy::dotenv());
    let args = Args::try_parse()?;

    let program_name = "rsql";
    let version = env!("CARGO_PKG_VERSION");
    let detected_agent = detect_agent();
    let configuration_builder = ConfigurationBuilder::new(program_name, version).with_config();
    let configuration = configure_from_args(
        configuration_builder,
        &args,
        detected_agent.as_ref(),
        supports_color::on(Stream::Stdout).is_some(),
    )?;
    let output = Output::new(Box::<StdoutWriter>::default());

    let exit_code = execute(args, configuration, output).await?;
    std::process::exit(exit_code);
}

fn configure_from_args(
    mut configuration_builder: ConfigurationBuilder,
    args: &Args,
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

    if let Some(format) = &args.shell_args.format {
        configuration_builder = configuration_builder.with_results_format(format);
    }
    if let Some(header) = &args.shell_args.header {
        configuration_builder = configuration_builder.with_results_header(*header);
    }
    if let Some(footer) = &args.shell_args.footer {
        configuration_builder = configuration_builder.with_results_footer(*footer);
    }
    if let Some(timer) = &args.shell_args.timer {
        configuration_builder = configuration_builder.with_results_timer(*timer);
    }
    if let Some(rows) = &args.shell_args.rows {
        configuration_builder = configuration_builder.with_results_rows(*rows);
    }
    if let Some(changes) = &args.shell_args.changes {
        configuration_builder = configuration_builder.with_results_changes(*changes);
    }
    if let Some(limit) = &args.shell_args.limit {
        configuration_builder = configuration_builder.with_results_limit(*limit);
    }
    if let Some(max_cell_bytes) = &args.shell_args.max_cell_bytes {
        configuration_builder = configuration_builder.with_results_max_cell_bytes(*max_cell_bytes);
    }
    if let Some(bail) = &args.shell_args.bail {
        configuration_builder = configuration_builder.with_bail_on_error(*bail);
    }
    if let Some(read_only) = &args.shell_args.read_only {
        configuration_builder = configuration_builder.with_read_only(*read_only);
    }
    if let Some(sql_only) = &args.shell_args.sql_only {
        configuration_builder = configuration_builder.with_sql_only(*sql_only);
    }
    if let Some(timeout) = &args.shell_args.timeout {
        let duration = parse_duration(timeout)?;
        configuration_builder = configuration_builder.with_query_timeout(Some(duration));
    }

    let mut configuration = configuration_builder.build();
    configuration.results_format = resolve_agent_output_format(
        args.shell_args.format.as_deref(),
        agent_mode,
        args.version,
        &configuration.results_format,
    );
    if args.shell_args.bail.is_none() && (agent_mode || is_non_interactive) {
        configuration.bail_on_error = true;
    }
    if args.shell_args.footer.is_none() && agent_mode {
        configuration.results_footer = false;
    }
    if args.shell_args.max_cell_bytes.is_none()
        && agent_mode
        && configuration.results_max_cell_bytes == 0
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
        let config = configure_from_args(builder, &args, Some(&detected), true)?;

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
        let config = configure_from_args(builder, &args, None, true)?;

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
            true,
        )?;
        assert!(!config.bail_on_error);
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
}
