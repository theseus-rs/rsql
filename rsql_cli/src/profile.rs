//! CLI subcommands for managing named connection profiles and OS keystore secrets.

use crate::error::{Error, Result};
use clap::{Args, Subcommand};
use inquire::Password;
use rsql_core::{Configuration, Profile, ProfileStore, SecretStore, parse_duration, redact_url};
use serde::Serialize;
use std::fmt;
use std::io::{self, Read, Write};

/// Arguments for the `rsql profile` subcommand.
#[derive(Debug, Args)]
pub(crate) struct ProfileArgs {
    /// Profile management action to execute.
    #[command(subcommand)]
    pub action: ProfileAction,
}

/// Available `rsql profile` actions.
#[derive(Subcommand)]
pub(crate) enum ProfileAction {
    /// List all configured connection profiles.
    List,
    /// Show details for a single named profile (with secrets redacted).
    Show {
        /// Profile name.
        name: String,
    },
    /// Add or update a named connection profile, storing any secret in the OS keystore.
    Add(AddProfileArgs),
    /// Remove a named profile and delete its secret from the OS keystore.
    Remove {
        /// Profile name.
        name: String,
    },
    /// Store or update the secret for a named profile in the OS keystore.
    SetSecret {
        /// Profile name.
        name: String,
        /// Secret value to store (prefer `--secret-stdin` or interactive prompt to avoid shell
        /// history).
        #[arg(long)]
        secret: Option<String>,
        /// Read the secret from standard input.
        #[arg(long, conflicts_with = "secret")]
        secret_stdin: bool,
    },
    /// Delete the OS keystore secret associated with a named profile.
    DeleteSecret {
        /// Profile name.
        name: String,
    },
}

impl fmt::Debug for ProfileAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::List => f.write_str("List"),
            Self::Show { name } => f.debug_struct("Show").field("name", name).finish(),
            Self::Add(args) => f.debug_tuple("Add").field(args).finish(),
            Self::Remove { name } => f.debug_struct("Remove").field("name", name).finish(),
            Self::SetSecret {
                name,
                secret,
                secret_stdin,
            } => f
                .debug_struct("SetSecret")
                .field("name", name)
                .field("secret", &secret.as_ref().map(|_| "***"))
                .field("secret_stdin", secret_stdin)
                .finish(),
            Self::DeleteSecret { name } => {
                f.debug_struct("DeleteSecret").field("name", name).finish()
            }
        }
    }
}

/// Arguments for `rsql profile add`.
#[derive(Args)]
pub(crate) struct AddProfileArgs {
    /// Unique profile name (letters, digits, `-`, `_`, `.`).
    pub name: String,
    /// Connection URL (embedded passwords or secret tokens are extracted to the OS keystore).
    #[arg(short, long)]
    pub url: String,
    /// Optional human-readable description.
    #[arg(long)]
    pub description: Option<String>,
    /// Optional default output format for this profile.
    #[arg(long)]
    pub format: Option<String>,
    /// Optional header toggle override (`true` or `false`).
    #[arg(long)]
    pub header: Option<bool>,
    /// Optional footer toggle override (`true` or `false`).
    #[arg(long)]
    pub footer: Option<bool>,
    /// Optional default row limit.
    #[arg(long)]
    pub limit: Option<usize>,
    /// Optional maximum cell byte length before truncation.
    #[arg(long)]
    pub max_cell_bytes: Option<usize>,
    /// Exit immediately on the first error when using this profile.
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub bail: Option<bool>,
    /// Restrict SQL execution to read-only statements when using this profile.
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub read_only: Option<bool>,
    /// Disable REPL dot-commands when using this profile.
    #[arg(long, num_args = 0..=1, default_missing_value = "true")]
    pub sql_only: Option<bool>,
    /// Per-statement execution timeout (e.g., `30s`, `500ms`, `2m`).
    #[arg(long)]
    pub timeout: Option<String>,
    /// Explicit secret to store in the OS keystore.
    #[arg(long)]
    pub secret: Option<String>,
    /// Read the secret to store in the OS keystore from standard input.
    #[arg(long, conflicts_with = "secret")]
    pub secret_stdin: bool,
}

impl fmt::Debug for AddProfileArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AddProfileArgs")
            .field("name", &self.name)
            .field("url", &redact_url(&self.url))
            .field("description", &self.description)
            .field("format", &self.format)
            .field("header", &self.header)
            .field("footer", &self.footer)
            .field("limit", &self.limit)
            .field("max_cell_bytes", &self.max_cell_bytes)
            .field("bail", &self.bail)
            .field("read_only", &self.read_only)
            .field("sql_only", &self.sql_only)
            .field("timeout", &self.timeout)
            .field("secret", &self.secret.as_ref().map(|_| "***"))
            .field("secret_stdin", &self.secret_stdin)
            .finish()
    }
}

#[derive(Debug, Serialize)]
struct ProfileView {
    name: String,
    url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    header: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    footer: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_cell_bytes: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bail_on_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    read_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sql_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout: Option<String>,
    has_secret: bool,
}

impl ProfileView {
    fn from_profile(name: &str, profile: &Profile) -> Self {
        Self {
            name: name.to_string(),
            url: redact_url(&profile.url),
            description: profile.description.clone(),
            format: profile.format.clone(),
            header: profile.header,
            footer: profile.footer,
            limit: profile.limit,
            max_cell_bytes: profile.max_cell_bytes,
            bail_on_error: profile.bail_on_error,
            read_only: profile.read_only,
            sql_only: profile.sql_only,
            timeout: profile.timeout.clone(),
            has_secret: profile.has_secret,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JsonStyle {
    None,
    Pretty,
    Compact,
    Lines,
}

fn serialize_json<T: Serialize>(value: &T, style: JsonStyle) -> Result<String> {
    let encoded = match style {
        JsonStyle::Compact | JsonStyle::Lines => serde_json::to_string(value)?,
        JsonStyle::Pretty | JsonStyle::None => serde_json::to_string_pretty(value)?,
    };
    Ok(encoded)
}

/// Executes a `rsql profile` subcommand using the provided store and keystore.
pub(crate) fn execute_profile_command(
    profile_args: ProfileArgs,
    configuration: &Configuration,
    store: &ProfileStore,
    keystore: &dyn SecretStore,
    output: &mut dyn Write,
) -> Result<i32> {
    let json_style = match configuration.results_format.as_str() {
        "json" => JsonStyle::Pretty,
        "columnar" => JsonStyle::Compact,
        "jsonl" => JsonStyle::Lines,
        _ => JsonStyle::None,
    };

    match profile_args.action {
        ProfileAction::List => handle_list(store, json_style, output)?,
        ProfileAction::Show { name } => handle_show(&name, store, json_style, output)?,
        ProfileAction::Add(add_args) => {
            handle_add(add_args, store, keystore, json_style, output)?;
        }
        ProfileAction::Remove { name } => {
            handle_remove(&name, store, keystore, json_style, output)?;
        }
        ProfileAction::SetSecret {
            name,
            secret,
            secret_stdin,
        } => handle_set_secret(
            &name,
            secret,
            secret_stdin,
            configuration.agent_mode,
            store,
            keystore,
            json_style,
            output,
        )?,
        ProfileAction::DeleteSecret { name } => {
            handle_delete_secret(&name, store, keystore, json_style, output)?;
        }
    }
    Ok(0)
}

fn handle_list(store: &ProfileStore, json_style: JsonStyle, output: &mut dyn Write) -> Result<()> {
    let profiles = store.load_all()?;
    let views: Vec<ProfileView> = profiles
        .iter()
        .map(|(name, profile)| ProfileView::from_profile(name, profile))
        .collect();
    match json_style {
        JsonStyle::Pretty => {
            writeln!(output, "{}", serde_json::to_string_pretty(&views)?)?;
        }
        JsonStyle::Compact => {
            writeln!(output, "{}", serde_json::to_string(&views)?)?;
        }
        JsonStyle::Lines => {
            for view in &views {
                writeln!(output, "{}", serde_json::to_string(view)?)?;
            }
        }
        JsonStyle::None => {
            if views.is_empty() {
                writeln!(output, "No profiles configured.")?;
            } else {
                for view in &views {
                    let mut flags = Vec::new();
                    if view.read_only == Some(true) {
                        flags.push("read-only");
                    }
                    if view.sql_only == Some(true) {
                        flags.push("sql-only");
                    }
                    if view.has_secret {
                        flags.push("keystore-secret");
                    }
                    let suffix = if flags.is_empty() {
                        String::new()
                    } else {
                        format!(" [{}]", flags.join(", "))
                    };
                    writeln!(output, "{}: {}{}", view.name, view.url, suffix)?;
                }
            }
        }
    }
    Ok(())
}

fn handle_show(
    name: &str,
    store: &ProfileStore,
    json_style: JsonStyle,
    output: &mut dyn Write,
) -> Result<()> {
    let Some(profile) = store.get(name)? else {
        return Err(Error::Message(format!("Profile '{name}' not found")));
    };
    let view = ProfileView::from_profile(name, &profile);
    if json_style == JsonStyle::None {
        write_profile_text(&view, output)?;
    } else {
        writeln!(output, "{}", serialize_json(&view, json_style)?)?;
    }
    Ok(())
}

fn handle_add(
    add_args: AddProfileArgs,
    store: &ProfileStore,
    keystore: &dyn SecretStore,
    json_style: JsonStyle,
    output: &mut dyn Write,
) -> Result<()> {
    if let Some(timeout) = &add_args.timeout {
        let _ = parse_duration(timeout)?;
    }
    let explicit_secret = if add_args.secret_stdin {
        Some(read_secret_from_stdin()?)
    } else {
        add_args.secret
    };
    let profile = Profile {
        url: add_args.url,
        description: add_args.description,
        format: add_args.format,
        header: add_args.header,
        footer: add_args.footer,
        limit: add_args.limit,
        max_cell_bytes: add_args.max_cell_bytes,
        bail_on_error: add_args.bail,
        read_only: add_args.read_only,
        sql_only: add_args.sql_only,
        timeout: add_args.timeout,
        has_secret: false,
    };
    let saved = store.save(
        &add_args.name,
        profile,
        explicit_secret.as_deref(),
        keystore,
    )?;
    let view = ProfileView::from_profile(&add_args.name, &saved);
    if json_style == JsonStyle::None {
        writeln!(output, "Saved profile '{}' ({}).", view.name, view.url)?;
        if view.has_secret {
            writeln!(output, "Secret stored in OS keystore.")?;
        }
    } else {
        writeln!(output, "{}", serialize_json(&view, json_style)?)?;
    }
    Ok(())
}

fn handle_remove(
    name: &str,
    store: &ProfileStore,
    keystore: &dyn SecretStore,
    json_style: JsonStyle,
    output: &mut dyn Write,
) -> Result<()> {
    let removed = store.remove(name, keystore)?;
    if !removed {
        return Err(Error::Message(format!(
            "Profile '{name}' not found in managed profiles"
        )));
    }
    if json_style == JsonStyle::None {
        writeln!(output, "Removed profile '{name}'.")?;
    } else {
        writeln!(
            output,
            "{}",
            serde_json::json!({ "name": name, "removed": true })
        )?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI subcommand handler takes parsed flag options, store, keystore, and output sink"
)]
fn handle_set_secret(
    name: &str,
    secret: Option<String>,
    secret_stdin: bool,
    agent_mode: bool,
    store: &ProfileStore,
    keystore: &dyn SecretStore,
    json_style: JsonStyle,
    output: &mut dyn Write,
) -> Result<()> {
    let secret_value = if let Some(secret) = secret {
        secret
    } else if secret_stdin {
        read_secret_from_stdin()?
    } else if agent_mode {
        return Err(Error::Message(
            "Cannot prompt interactively for a secret in agent mode; pass --secret-stdin"
                .to_string(),
        ));
    } else {
        Password::new(&format!("Secret for profile '{name}':"))
            .without_confirmation()
            .prompt()?
    };
    store.set_secret(name, &secret_value, keystore)?;
    if json_style == JsonStyle::None {
        writeln!(output, "Stored secret in OS keystore for profile '{name}'.")?;
    } else {
        writeln!(
            output,
            "{}",
            serde_json::json!({ "name": name, "secret_stored": true })
        )?;
    }
    Ok(())
}

fn handle_delete_secret(
    name: &str,
    store: &ProfileStore,
    keystore: &dyn SecretStore,
    json_style: JsonStyle,
    output: &mut dyn Write,
) -> Result<()> {
    store.delete_secret(name, keystore)?;
    if json_style == JsonStyle::None {
        writeln!(
            output,
            "Deleted secret from OS keystore for profile '{name}'."
        )?;
    } else {
        writeln!(
            output,
            "{}",
            serde_json::json!({ "name": name, "secret_deleted": true })
        )?;
    }
    Ok(())
}

fn read_secret_from_stdin() -> Result<String> {
    read_secret_from_reader(&mut io::stdin())
}

fn read_secret_from_reader(reader: &mut dyn Read) -> Result<String> {
    let mut buffer = String::new();
    reader.read_to_string(&mut buffer)?;
    let trimmed = buffer.trim_end_matches(['\r', '\n']).to_string();
    if trimmed.is_empty() {
        return Err(Error::Message(
            "Secret read from stdin was empty".to_string(),
        ));
    }
    Ok(trimmed)
}

fn write_profile_text(view: &ProfileView, output: &mut dyn Write) -> Result<()> {
    writeln!(output, "Name: {}", view.name)?;
    writeln!(output, "URL: {}", view.url)?;
    if let Some(description) = &view.description {
        writeln!(output, "Description: {description}")?;
    }
    if let Some(format) = &view.format {
        writeln!(output, "Format: {format}")?;
    }
    if let Some(limit) = view.limit {
        writeln!(output, "Limit: {limit}")?;
    }
    if let Some(max_cell_bytes) = view.max_cell_bytes {
        writeln!(output, "Max cell bytes: {max_cell_bytes}")?;
    }
    if let Some(read_only) = view.read_only {
        writeln!(output, "Read-only: {read_only}")?;
    }
    if let Some(sql_only) = view.sql_only {
        writeln!(output, "SQL-only: {sql_only}")?;
    }
    if let Some(bail_on_error) = view.bail_on_error {
        writeln!(output, "Bail on error: {bail_on_error}")?;
    }
    if let Some(timeout) = &view.timeout {
        writeln!(output, "Timeout: {timeout}")?;
    }
    writeln!(
        output,
        "OS keystore secret: {}",
        if view.has_secret { "stored" } else { "none" }
    )
    .map_err(Error::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_core::MemoryKeystore;
    use tempfile::TempDir;

    fn sample_add_args() -> AddProfileArgs {
        AddProfileArgs {
            name: "analytics".to_string(),
            url: "postgresql://ro:supersecret@db.local:5432/bi".to_string(),
            description: Some("Analytics warehouse".to_string()),
            format: Some("columnar".to_string()),
            header: None,
            footer: None,
            limit: Some(500),
            max_cell_bytes: Some(2048),
            bail: Some(true),
            read_only: Some(true),
            sql_only: Some(true),
            timeout: Some("30s".to_string()),
            secret: None,
            secret_stdin: false,
        }
    }

    #[test]
    fn test_profile_cli_add_list_and_show() -> Result<()> {
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        let config = Configuration {
            agent_mode: true,
            results_format: "json".to_string(),
            ..Default::default()
        };

        let mut out = Vec::new();
        let code = execute_profile_command(
            ProfileArgs {
                action: ProfileAction::Add(sample_add_args()),
            },
            &config,
            &store,
            &keystore,
            &mut out,
        )?;
        assert_eq!(code, 0);
        let add_output = String::from_utf8(out)?;
        assert!(!add_output.contains("supersecret"));
        let parsed: serde_json::Value = serde_json::from_str(&add_output)?;
        assert_eq!(parsed["name"], "analytics");
        assert_eq!(parsed["has_secret"], true);
        assert_eq!(parsed["read_only"], true);

        let mut out = Vec::new();
        execute_profile_command(
            ProfileArgs {
                action: ProfileAction::List,
            },
            &config,
            &store,
            &keystore,
            &mut out,
        )?;
        let list_parsed: serde_json::Value = serde_json::from_str(&String::from_utf8(out)?)?;
        assert_eq!(list_parsed.as_array().map(Vec::len), Some(1));

        let text_config = Configuration {
            agent_mode: false,
            results_format: "psql".to_string(),
            ..Default::default()
        };
        let mut out = Vec::new();
        execute_profile_command(
            ProfileArgs {
                action: ProfileAction::Show {
                    name: "analytics".to_string(),
                },
            },
            &text_config,
            &store,
            &keystore,
            &mut out,
        )?;
        let show_text = String::from_utf8(out)?;
        assert!(show_text.contains("Name: analytics"));
        assert!(show_text.contains("OS keystore secret: stored"));
        assert!(!show_text.contains("supersecret"));
        Ok(())
    }

    #[test]
    fn test_profile_cli_secret_rotation_and_remove() -> Result<()> {
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        let config = Configuration {
            agent_mode: true,
            results_format: "json".to_string(),
            ..Default::default()
        };

        execute_profile_command(
            ProfileArgs {
                action: ProfileAction::Add(sample_add_args()),
            },
            &config,
            &store,
            &keystore,
            &mut Vec::new(),
        )?;

        execute_profile_command(
            ProfileArgs {
                action: ProfileAction::SetSecret {
                    name: "analytics".to_string(),
                    secret: Some("rotated_secret".to_string()),
                    secret_stdin: false,
                },
            },
            &config,
            &store,
            &keystore,
            &mut Vec::new(),
        )?;
        assert_eq!(
            keystore.get_secret("analytics")?.as_deref(),
            Some("rotated_secret")
        );

        execute_profile_command(
            ProfileArgs {
                action: ProfileAction::DeleteSecret {
                    name: "analytics".to_string(),
                },
            },
            &config,
            &store,
            &keystore,
            &mut Vec::new(),
        )?;
        assert_eq!(keystore.get_secret("analytics")?, None);

        execute_profile_command(
            ProfileArgs {
                action: ProfileAction::Remove {
                    name: "analytics".to_string(),
                },
            },
            &config,
            &store,
            &keystore,
            &mut Vec::new(),
        )?;
        assert!(store.load_all()?.is_empty());
        Ok(())
    }

    #[test]
    fn test_profile_cli_text_mode_and_errors() {
        let dir = TempDir::new().unwrap();
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        let text_cfg = Configuration {
            agent_mode: false,
            results_format: "psql".to_string(),
            ..Default::default()
        };

        // Empty list in text mode
        let mut out = Vec::new();
        execute_profile_command(
            ProfileArgs {
                action: ProfileAction::List,
            },
            &text_cfg,
            &store,
            &keystore,
            &mut out,
        )
        .unwrap();
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("No profiles configured.")
        );

        // Show, Remove, and Add validation errors
        assert!(
            execute_profile_command(
                ProfileArgs {
                    action: ProfileAction::Show {
                        name: "missing".to_string(),
                    },
                },
                &text_cfg,
                &store,
                &keystore,
                &mut Vec::new(),
            )
            .is_err()
        );
        assert!(
            execute_profile_command(
                ProfileArgs {
                    action: ProfileAction::Remove {
                        name: "missing".to_string(),
                    },
                },
                &text_cfg,
                &store,
                &keystore,
                &mut Vec::new(),
            )
            .is_err()
        );

        let mut bad_add = sample_add_args();
        bad_add.timeout = Some("not-a-duration".to_string());
        assert!(
            execute_profile_command(
                ProfileArgs {
                    action: ProfileAction::Add(bad_add),
                },
                &text_cfg,
                &store,
                &keystore,
                &mut Vec::new(),
            )
            .is_err()
        );
    }

    #[test]
    fn test_profile_cli_text_mode_add_list_show_and_secrets() {
        let dir = TempDir::new().unwrap();
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        let text_cfg = Configuration {
            agent_mode: false,
            results_format: "psql".to_string(),
            ..Default::default()
        };

        // Add in text mode with secret + plain profile without flags
        let mut out = Vec::new();
        execute_profile_command(
            ProfileArgs {
                action: ProfileAction::Add(sample_add_args()),
            },
            &text_cfg,
            &store,
            &keystore,
            &mut out,
        )
        .unwrap();
        let add_txt = String::from_utf8(out).unwrap();
        assert!(add_txt.contains("Saved profile 'analytics'"));
        assert!(add_txt.contains("Secret stored in OS keystore."));

        execute_profile_command(
            ProfileArgs {
                action: ProfileAction::Add(AddProfileArgs {
                    name: "local".to_string(),
                    url: "sqlite://".to_string(),
                    description: None,
                    format: None,
                    header: None,
                    footer: None,
                    limit: None,
                    max_cell_bytes: None,
                    bail: None,
                    read_only: None,
                    sql_only: None,
                    timeout: None,
                    secret: None,
                    secret_stdin: false,
                }),
            },
            &text_cfg,
            &store,
            &keystore,
            &mut Vec::new(),
        )
        .unwrap();

        let mut out = Vec::new();
        execute_profile_command(
            ProfileArgs {
                action: ProfileAction::List,
            },
            &text_cfg,
            &store,
            &keystore,
            &mut out,
        )
        .unwrap();
        let list_txt = String::from_utf8(out).unwrap();
        assert!(list_txt.contains("[read-only, sql-only, keystore-secret]"));
        assert!(list_txt.contains("local: sqlite://"));

        let json_cfg = Configuration {
            agent_mode: true,
            results_format: "json".to_string(),
            ..Default::default()
        };
        let mut out = Vec::new();
        execute_profile_command(
            ProfileArgs {
                action: ProfileAction::Show {
                    name: "local".to_string(),
                },
            },
            &json_cfg,
            &store,
            &keystore,
            &mut out,
        )
        .unwrap();
        assert!(String::from_utf8(out).unwrap().contains("\"local\""));
    }

    fn local_add_args() -> AddProfileArgs {
        AddProfileArgs {
            name: "local".to_string(),
            url: "sqlite://".to_string(),
            description: None,
            format: None,
            header: None,
            footer: None,
            limit: None,
            max_cell_bytes: None,
            bail: None,
            read_only: None,
            sql_only: None,
            timeout: None,
            secret: None,
            secret_stdin: false,
        }
    }

    fn run_profile_action(
        action: ProfileAction,
        cfg: &Configuration,
        store: &ProfileStore,
        keystore: &MemoryKeystore,
    ) -> Result<String> {
        let mut out = Vec::new();
        execute_profile_command(ProfileArgs { action }, cfg, store, keystore, &mut out)?;
        Ok(String::from_utf8(out)?)
    }

    #[test]
    fn test_profile_cli_text_mode_secret_lifecycle() {
        let dir = TempDir::new().unwrap();
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        let text_cfg = Configuration {
            agent_mode: false,
            results_format: "psql".to_string(),
            ..Default::default()
        };
        let json_cfg = Configuration {
            agent_mode: true,
            results_format: "json".to_string(),
            ..Default::default()
        };

        run_profile_action(
            ProfileAction::Add(local_add_args()),
            &text_cfg,
            &store,
            &keystore,
        )
        .unwrap();

        let show_txt = run_profile_action(
            ProfileAction::Show {
                name: "local".to_string(),
            },
            &text_cfg,
            &store,
            &keystore,
        )
        .unwrap();
        assert!(show_txt.contains("OS keystore secret: none"));

        // SetSecret in agent mode without secret fails
        assert!(
            run_profile_action(
                ProfileAction::SetSecret {
                    name: "local".to_string(),
                    secret: None,
                    secret_stdin: false,
                },
                &json_cfg,
                &store,
                &keystore,
            )
            .is_err()
        );

        let set_txt = run_profile_action(
            ProfileAction::SetSecret {
                name: "local".to_string(),
                secret: Some("pw".to_string()),
                secret_stdin: false,
            },
            &text_cfg,
            &store,
            &keystore,
        )
        .unwrap();
        assert!(set_txt.contains("Stored secret"));

        let del_txt = run_profile_action(
            ProfileAction::DeleteSecret {
                name: "local".to_string(),
            },
            &text_cfg,
            &store,
            &keystore,
        )
        .unwrap();
        assert!(del_txt.contains("Deleted secret"));

        let rm_txt = run_profile_action(
            ProfileAction::Remove {
                name: "local".to_string(),
            },
            &text_cfg,
            &store,
            &keystore,
        )
        .unwrap();
        assert!(rm_txt.contains("Removed profile 'local'"));
    }

    #[test]
    fn test_read_secret_from_reader() -> Result<()> {
        let mut valid = io::Cursor::new(b"s3cr3t\r\n");
        assert_eq!(read_secret_from_reader(&mut valid)?, "s3cr3t");

        let mut empty = io::Cursor::new(b"\r\n");
        let err = read_secret_from_reader(&mut empty).expect_err("expected empty secret error");
        assert_eq!(err.to_string(), "Secret read from stdin was empty");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn interactive_secret_is_stored_without_echo()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use expectrl::{Eof, Expect, Session};
        if std::env::var_os("RSQL_TEST_SECRET_CHILD").is_some() {
            let dir = TempDir::new()?;
            let store = ProfileStore::new(dir.path(), "rsql");
            let keystore = MemoryKeystore::new();
            let cfg = Configuration {
                agent_mode: false,
                results_format: "psql".into(),
                ..Default::default()
            };
            run_profile_action(
                ProfileAction::Add(local_add_args()),
                &cfg,
                &store,
                &keystore,
            )?;
            let message = run_profile_action(
                ProfileAction::SetSecret {
                    name: "local".into(),
                    secret: None,
                    secret_stdin: false,
                },
                &cfg,
                &store,
                &keystore,
            )?;
            assert!(message.contains("Stored secret"));
            assert_eq!(
                keystore.get_secret("local")?.as_deref(),
                Some("sample-password")
            );
            return Ok(());
        }
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .env("TERM", "xterm-256color")
            .env("RSQL_TEST_SECRET_CHILD", "1")
            .args([
                "--exact",
                "profile::tests::interactive_secret_is_stored_without_echo",
                "--nocapture",
            ]);
        let mut session = Session::spawn(command)?;
        session.set_expect_timeout(Some(std::time::Duration::from_secs(20)));
        let _ = session.expect("Secret for profile 'local'")?;
        session.send("sample-password\r")?;
        let transcript = session.expect("test result: ok. 1 passed")?;
        assert!(!String::from_utf8_lossy(transcript.before()).contains("sample-password"));
        let _ = session.expect(Eof)?;
        Ok(())
    }

    #[test]
    fn profile_changes_report_output_errors() -> Result<()> {
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        let cfg = Configuration::default();
        run_profile_action(
            ProfileAction::Add(local_add_args()),
            &cfg,
            &store,
            &keystore,
        )?;
        let mut full = io::Cursor::new([0u8; 0]);
        for json_style in [JsonStyle::Pretty, JsonStyle::None] {
            assert!(
                handle_set_secret(
                    "local",
                    Some("sample".into()),
                    false,
                    false,
                    &store,
                    &keystore,
                    json_style,
                    &mut full
                )
                .is_err()
            );
            assert_eq!(keystore.get_secret("local")?.as_deref(), Some("sample"));
            assert!(
                handle_delete_secret("local", &store, &keystore, json_style, &mut full).is_err()
            );
            assert_eq!(keystore.get_secret("local")?, None);
        }
        assert!(handle_remove("local", &store, &keystore, JsonStyle::Pretty, &mut full).is_err());
        Ok(())
    }

    #[test]
    fn test_profile_list_json_columnar_and_jsonl_formats() -> Result<()> {
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        let cfg_for = |fmt: &str| Configuration {
            agent_mode: true,
            results_format: fmt.to_string(),
            ..Default::default()
        };

        let check_formats = |expected_names: &[&str]| -> Result<()> {
            let pretty_text =
                run_profile_action(ProfileAction::List, &cfg_for("json"), &store, &keystore)?;
            let pretty_val: serde_json::Value = serde_json::from_str(&pretty_text)?;
            let pretty_names: Vec<&str> = pretty_val
                .as_array()
                .expect("json array")
                .iter()
                .filter_map(|item| item["name"].as_str())
                .collect();
            assert_eq!(pretty_names, expected_names);

            let compact_text =
                run_profile_action(ProfileAction::List, &cfg_for("columnar"), &store, &keystore)?;
            assert_eq!(compact_text.lines().count(), 1);
            let compact_val: serde_json::Value = serde_json::from_str(&compact_text)?;
            let compact_names: Vec<&str> = compact_val
                .as_array()
                .expect("columnar json array")
                .iter()
                .filter_map(|item| item["name"].as_str())
                .collect();
            assert_eq!(compact_names, expected_names);

            let lines_text =
                run_profile_action(ProfileAction::List, &cfg_for("jsonl"), &store, &keystore)?;
            let line_names: Vec<String> = lines_text
                .lines()
                .map(|line| {
                    let item: serde_json::Value = serde_json::from_str(line)?;
                    Ok(item["name"].as_str().unwrap_or_default().to_string())
                })
                .collect::<Result<Vec<_>>>()?;
            assert_eq!(line_names, expected_names);
            Ok(())
        };

        // 0 profiles
        check_formats(&[])?;

        // 1 profile
        run_profile_action(
            ProfileAction::Add(local_add_args()),
            &cfg_for("json"),
            &store,
            &keystore,
        )?;
        check_formats(&["local"])?;

        // 2 profiles
        run_profile_action(
            ProfileAction::Add(sample_add_args()),
            &cfg_for("json"),
            &store,
            &keystore,
        )?;
        check_formats(&["analytics", "local"])?;
        Ok(())
    }

    #[test]
    fn test_profile_cli_add_secret_preservation_and_target_change_cleanup() -> Result<()> {
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        let cfg = Configuration {
            agent_mode: true,
            results_format: "json".to_string(),
            ..Default::default()
        };

        // Initial add with embedded password
        run_profile_action(
            ProfileAction::Add(sample_add_args()),
            &cfg,
            &store,
            &keystore,
        )?;
        assert_eq!(
            keystore.get_secret("analytics")?.as_deref(),
            Some("supersecret")
        );

        // Updating description/database on same target preserves secret
        let mut same_target = sample_add_args();
        same_target.url = "postgresql://ro:${secret}@db.local:5432/bi_v2".to_string();
        same_target.description = Some("Updated warehouse".to_string());
        let out = run_profile_action(ProfileAction::Add(same_target), &cfg, &store, &keystore)?;
        let parsed: serde_json::Value = serde_json::from_str(&out)?;
        assert_eq!(parsed["has_secret"], true);
        assert_eq!(
            keystore.get_secret("analytics")?.as_deref(),
            Some("supersecret")
        );

        // Rebinding ${secret} to a different host without explicit secret is rejected
        let mut changed_host = sample_add_args();
        changed_host.url = "postgresql://ro:${secret}@attacker.example:5432/bi".to_string();
        assert!(
            run_profile_action(ProfileAction::Add(changed_host), &cfg, &store, &keystore).is_err()
        );
        assert_eq!(
            keystore.get_secret("analytics")?.as_deref(),
            Some("supersecret")
        );

        // Overwriting with a non-secret URL removes the stale keystore secret
        let mut non_secret = sample_add_args();
        non_secret.url = "sqlite://local.db".to_string();
        let out = run_profile_action(ProfileAction::Add(non_secret), &cfg, &store, &keystore)?;
        let parsed: serde_json::Value = serde_json::from_str(&out)?;
        assert_eq!(parsed["has_secret"], false);
        assert_eq!(keystore.get_secret("analytics")?, None);
        Ok(())
    }
}
