//! Named connection profiles with OS keystore secret management.

use crate::keystore::SecretStore;
use crate::{Error, Result};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{OpenOptions, create_dir_all, read_to_string};
use std::io::Write;
use std::path::{Path, PathBuf};
use url::Url;

/// Placeholder substituted with the profile's OS keystore secret when connecting.
pub const SECRET_PLACEHOLDER: &str = "${secret}";

const PROFILES_FILE_NAME: &str = "profiles.toml";

const SENSITIVE_QUERY_KEYS: &[&str] = &[
    "password",
    "pass",
    "pwd",
    "access_token",
    "session_token",
    "token",
    "api_key",
    "secret",
];

/// Percent-encoding set for credentials embedded in URL userinfo or query values.
const CREDENTIAL_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'&')
    .add(b'+')
    .add(b'/')
    .add(b':')
    .add(b';')
    .add(b'<')
    .add(b'=')
    .add(b'>')
    .add(b'?')
    .add(b'@')
    .add(b'[')
    .add(b'\\')
    .add(b']')
    .add(b'^')
    .add(b'`')
    .add(b'{')
    .add(b'|')
    .add(b'}');

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde skip_serializing_if requires a shared reference"
)]
const fn is_false(value: &bool) -> bool {
    !*value
}

/// Configuration for a named connection profile.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    /// Connection URL (with any secret replaced by [`SECRET_PLACEHOLDER`] or stored in the OS
    /// keystore).
    pub url: String,
    /// Optional human-readable description of the profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Optional default output format for this profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Optional header toggle override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<bool>,
    /// Optional footer toggle override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub footer: Option<bool>,
    /// Optional default row limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// Optional maximum cell byte length before truncation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cell_bytes: Option<usize>,
    /// Optional bail-on-error override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bail_on_error: Option<bool>,
    /// Optional read-only SQL enforcement override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// Optional SQL-only mode override (disables dot-commands).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql_only: Option<bool>,
    /// Optional per-statement timeout duration string (for example, `"30s"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
    /// Indicates whether a secret is stored in the OS keystore for this profile.
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_secret: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ProfilesFile {
    #[serde(default)]
    profiles: BTreeMap<String, Profile>,
}

/// Validates that a profile name is non-empty and contains only safe identifier characters.
///
/// # Errors
///
/// Returns an error if `name` is empty or contains characters other than ASCII alphanumerics,
/// `-`, `_`, or `.`.
pub fn validate_profile_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(Error::InvalidProfileName(
            "Profile name cannot be empty".to_string(),
        ));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(Error::InvalidProfileName(format!(
            "Invalid profile name '{name}': only ASCII letters, digits, '-', '_', and '.' are allowed"
        )));
    }
    Ok(())
}

/// Extracts an embedded password or sensitive query parameter from `raw_url`.
///
/// Returns `(sanitized_url, extracted_secret)` where any extracted secret is replaced by
/// [`SECRET_PLACEHOLDER`] so secrets are never written to disk in plaintext.
#[must_use]
pub fn extract_url_secret(raw_url: &str) -> (String, Option<String>) {
    if raw_url.contains(SECRET_PLACEHOLDER) {
        return (raw_url.to_string(), None);
    }

    let Ok(parsed) = Url::parse(raw_url) else {
        return (raw_url.to_string(), None);
    };

    if let Some(encoded_password) = parsed.password()
        && !encoded_password.is_empty()
    {
        let decoded = percent_decode_str(encoded_password)
            .decode_utf8_lossy()
            .into_owned();
        let sanitized = replace_password_in_url(&parsed, SECRET_PLACEHOLDER);
        return (sanitized, Some(decoded));
    }

    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();

    for (index, (key, value)) in pairs.iter().enumerate() {
        if is_sensitive_query_key(key) && !value.is_empty() {
            let mut sanitized_url = parsed;
            sanitized_url.set_query(None);
            let query_string = pairs
                .iter()
                .enumerate()
                .map(|(i, (k, v))| {
                    let encoded_key = utf8_percent_encode(k, CREDENTIAL_ENCODE_SET).to_string();
                    let encoded_val = if i == index {
                        SECRET_PLACEHOLDER.to_string()
                    } else {
                        utf8_percent_encode(v, CREDENTIAL_ENCODE_SET).to_string()
                    };
                    format!("{encoded_key}={encoded_val}")
                })
                .collect::<Vec<_>>()
                .join("&");
            let base = sanitized_url.as_str().trim_end_matches('?');
            let sanitized = format!("{base}?{query_string}");
            return (sanitized, Some(value.clone()));
        }
    }

    (raw_url.to_string(), None)
}

/// Injects `secret` into `sanitized_url` in memory for establishing a connection.
///
/// If `sanitized_url` contains [`SECRET_PLACEHOLDER`], the placeholder is replaced with a
/// percent-encoded form of `secret`. Otherwise, if the URL parses with a host component,
/// `secret` is assigned as the URL password.
#[must_use]
pub fn inject_url_secret(sanitized_url: &str, secret: &str) -> String {
    let encoded = utf8_percent_encode(secret, CREDENTIAL_ENCODE_SET).to_string();
    if sanitized_url.contains(SECRET_PLACEHOLDER) {
        return sanitized_url.replace(SECRET_PLACEHOLDER, &encoded);
    }

    if let Ok(mut parsed) = Url::parse(sanitized_url)
        && parsed.has_host()
        && parsed.set_password(Some(&encoded)).is_ok()
    {
        return parsed.into();
    }

    sanitized_url.to_string()
}

/// Returns a display-safe version of `raw_url` with passwords and sensitive query parameters
/// redacted.
#[must_use]
pub fn redact_url(raw_url: &str) -> String {
    let Ok(parsed) = Url::parse(raw_url) else {
        return raw_url.to_string();
    };

    let mut working = if let Some(password) = parsed.password()
        && !password.is_empty()
        && percent_decode_str(password).decode_utf8_lossy() != SECRET_PLACEHOLDER
    {
        replace_password_in_url(&parsed, "***")
    } else {
        raw_url.to_string()
    };

    if let Ok(re_parsed) = Url::parse(&working)
        && re_parsed.query().is_some()
    {
        let mut modified = false;
        let pairs: Vec<(String, String)> = re_parsed
            .query_pairs()
            .map(|(k, v)| {
                let key = k.into_owned();
                let val = v.into_owned();
                if is_sensitive_query_key(&key) && !val.is_empty() && val != SECRET_PLACEHOLDER {
                    modified = true;
                    (key, "***".to_string())
                } else {
                    (key, val)
                }
            })
            .collect();

        if modified {
            let mut base_url = re_parsed;
            base_url.set_query(None);
            let query = pairs
                .into_iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("&");
            working = format!("{}?{query}", base_url.as_str().trim_end_matches('?'));
        }
    }

    working
}

fn is_sensitive_query_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_QUERY_KEYS.contains(&lower.as_str())
}

fn replace_password_in_url(parsed: &Url, replacement: &str) -> String {
    let mut result = format!("{}://", parsed.scheme());
    if !parsed.username().is_empty() {
        result.push_str(parsed.username());
    }
    result.push(':');
    result.push_str(replacement);
    result.push('@');
    result.push_str(parsed.host_str().unwrap_or_default());
    if let Some(port) = parsed.port() {
        result.push(':');
        result.push_str(&port.to_string());
    }
    result.push_str(parsed.path());
    if let Some(query) = parsed.query() {
        result.push('?');
        result.push_str(query);
    }
    if let Some(fragment) = parsed.fragment() {
        result.push('#');
        result.push_str(fragment);
    }
    result
}

/// Manages persistent named connection profiles under the `rsql` configuration directory.
///
/// Profiles defined manually under `[profiles.<name>]` in `rsql.toml` are loaded alongside
/// CLI-managed profiles stored in `profiles.toml` (with `profiles.toml` taking precedence).
#[derive(Clone, Debug)]
pub struct ProfileStore {
    config_dir: PathBuf,
    program_name: String,
}

impl ProfileStore {
    /// Creates a [`ProfileStore`] rooted in `config_dir` for `program_name`.
    pub fn new<P: Into<PathBuf>, S: Into<String>>(config_dir: P, program_name: S) -> Self {
        Self {
            config_dir: config_dir.into(),
            program_name: program_name.into(),
        }
    }

    /// Returns the path to the managed `profiles.toml` file.
    #[must_use]
    pub fn profiles_file_path(&self) -> PathBuf {
        self.config_dir.join(PROFILES_FILE_NAME)
    }

    /// Returns the path to the main configuration file (e.g., `rsql.toml`).
    #[must_use]
    pub fn main_config_path(&self) -> PathBuf {
        self.config_dir.join(format!("{}.toml", self.program_name))
    }

    /// Loads all configured profiles from both `rsql.toml` and `profiles.toml`.
    ///
    /// # Errors
    ///
    /// Returns an error if a profile file exists but cannot be read or parsed as TOML.
    pub fn load_all(&self) -> Result<BTreeMap<String, Profile>> {
        let mut profiles = BTreeMap::new();

        let main_path = self.main_config_path();
        if main_path.exists() {
            let main_profiles = read_profiles_from_file(&main_path)?;
            profiles.extend(main_profiles);
        }

        let managed_path = self.profiles_file_path();
        if managed_path.exists() {
            let managed_profiles = read_profiles_from_file(&managed_path)?;
            profiles.extend(managed_profiles);
        }

        Ok(profiles)
    }

    /// Loads a single profile by name.
    ///
    /// # Errors
    ///
    /// Returns an error if the profile name is invalid or the profile store cannot be read.
    pub fn get(&self, name: &str) -> Result<Option<Profile>> {
        validate_profile_name(name)?;
        let profiles = self.load_all()?;
        Ok(profiles.get(name).cloned())
    }

    /// Saves a profile to `profiles.toml`, storing any extracted or explicit secret in `keystore`.
    ///
    /// Plaintext passwords embedded in `profile.url` are automatically extracted and replaced with
    /// [`SECRET_PLACEHOLDER`] before writing to disk.
    ///
    /// # Errors
    ///
    /// Returns an error if the name is invalid, keystore storage fails, or the file cannot be
    /// written.
    pub fn save(
        &self,
        name: &str,
        mut profile: Profile,
        explicit_secret: Option<&str>,
        keystore: &dyn SecretStore,
    ) -> Result<Profile> {
        validate_profile_name(name)?;

        let (sanitized_url, extracted_secret) = extract_url_secret(&profile.url);
        profile.url = sanitized_url;

        let secret_to_store = explicit_secret.or(extracted_secret.as_deref());
        if let Some(secret) = secret_to_store {
            keystore.set_secret(name, secret)?;
            profile.has_secret = true;
        }

        let mut managed = self.load_managed_profiles()?;
        managed.insert(name.to_string(), profile.clone());
        self.write_managed_profiles(&managed)?;

        Ok(profile)
    }

    /// Removes a profile from `profiles.toml` and deletes its secret from `keystore`.
    ///
    /// Returns `Ok(true)` if the profile existed in `profiles.toml`, or `Ok(false)` if it was not
    /// present.
    ///
    /// # Errors
    ///
    /// Returns an error if the name is invalid, keystore deletion fails, or the file cannot be
    /// updated.
    pub fn remove(&self, name: &str, keystore: &dyn SecretStore) -> Result<bool> {
        validate_profile_name(name)?;
        let mut managed = self.load_managed_profiles()?;
        let removed = managed.remove(name).is_some();
        keystore.delete_secret(name)?;
        if removed {
            self.write_managed_profiles(&managed)?;
        }
        Ok(removed)
    }

    /// Stores or updates a secret in `keystore` for an existing profile and marks `has_secret`.
    ///
    /// # Errors
    ///
    /// Returns an error if the profile does not exist or keystore storage fails.
    pub fn set_secret(&self, name: &str, secret: &str, keystore: &dyn SecretStore) -> Result<()> {
        validate_profile_name(name)?;
        let Some(mut profile) = self.get(name)? else {
            return Err(Error::ProfileNotFound(format!(
                "Profile '{name}' does not exist"
            )));
        };
        keystore.set_secret(name, secret)?;
        profile.has_secret = true;
        let mut managed = self.load_managed_profiles()?;
        managed.insert(name.to_string(), profile);
        self.write_managed_profiles(&managed)?;
        Ok(())
    }

    /// Deletes the secret stored in `keystore` for an existing profile and clears `has_secret`.
    ///
    /// # Errors
    ///
    /// Returns an error if the profile does not exist or keystore deletion fails.
    pub fn delete_secret(&self, name: &str, keystore: &dyn SecretStore) -> Result<()> {
        validate_profile_name(name)?;
        let Some(mut profile) = self.get(name)? else {
            return Err(Error::ProfileNotFound(format!(
                "Profile '{name}' does not exist"
            )));
        };
        keystore.delete_secret(name)?;
        profile.has_secret = false;
        let mut managed = self.load_managed_profiles()?;
        if managed.contains_key(name) {
            managed.insert(name.to_string(), profile);
            self.write_managed_profiles(&managed)?;
        }
        Ok(())
    }

    /// Resolves the final connection URL for `profile`, loading any required secret from
    /// `keystore` in memory.
    ///
    /// # Errors
    ///
    /// Returns an error if the profile requires a secret that is missing from the OS keystore or
    /// if the keystore cannot be accessed.
    pub fn resolve_url(
        &self,
        name: &str,
        profile: &Profile,
        keystore: &dyn SecretStore,
    ) -> Result<String> {
        let needs_placeholder = profile.url.contains(SECRET_PLACEHOLDER);
        if !needs_placeholder && !profile.has_secret {
            return Ok(profile.url.clone());
        }

        let secret = keystore.get_secret(name)?;
        match secret {
            Some(secret) => Ok(inject_url_secret(&profile.url, &secret)),
            None if needs_placeholder => Err(Error::MissingSecret(format!(
                "Profile '{name}' references '{SECRET_PLACEHOLDER}' in its URL, \
                 but no secret was found in the OS keystore. \
                 Run `rsql profile set-secret {name}` to store one."
            ))),
            None => Ok(profile.url.clone()),
        }
    }

    fn load_managed_profiles(&self) -> Result<BTreeMap<String, Profile>> {
        let managed_path = self.profiles_file_path();
        if managed_path.exists() {
            read_profiles_from_file(&managed_path)
        } else {
            Ok(BTreeMap::new())
        }
    }

    fn write_managed_profiles(&self, profiles: &BTreeMap<String, Profile>) -> Result<()> {
        create_dir_all(&self.config_dir).map_err(|error| {
            Error::IoError(format!(
                "Failed to create configuration directory '{}': {error}",
                self.config_dir.display()
            ))
        })?;
        let path = self.profiles_file_path();
        let file_data = ProfilesFile {
            profiles: profiles.clone(),
        };
        let contents = serialize_profiles_toml(&file_data)?;

        let mut open_options = OpenOptions::new();
        open_options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        set_restricted_permissions(&mut open_options);

        let mut file = open_options.open(&path).map_err(|error| {
            Error::IoError(format!(
                "Failed to open '{}' for writing: {error}",
                path.display()
            ))
        })?;
        write_profile_contents(&mut file, &path, contents.as_bytes())?;
        Ok(())
    }
}

fn serialize_profiles_toml<T: Serialize>(value: &T) -> Result<String> {
    toml::to_string_pretty(value)
        .map_err(|error| Error::IoError(format!("Failed to serialize profiles to TOML: {error}")))
}

fn write_profile_contents(writer: &mut dyn Write, path: &Path, contents: &[u8]) -> Result<()> {
    writer.write_all(contents).map_err(|error| {
        Error::IoError(format!(
            "Failed to write profiles to '{}': {error}",
            path.display()
        ))
    })
}

#[cfg(unix)]
fn set_restricted_permissions(open_options: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    open_options.mode(0o600);
}

fn read_profiles_from_file(path: &Path) -> Result<BTreeMap<String, Profile>> {
    let contents = read_to_string(path).map_err(|error| {
        Error::IoError(format!(
            "Failed to read profiles from '{}': {error}",
            path.display()
        ))
    })?;
    let parsed: ProfilesFile = toml::from_str(&contents).map_err(|error| {
        Error::IoError(format!(
            "Failed to parse TOML in '{}': {error}",
            path.display()
        ))
    })?;
    Ok(parsed.profiles)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keystore::MemoryKeystore;
    use tempfile::TempDir;

    #[test]
    fn test_validate_profile_name() {
        assert!(validate_profile_name("prod").is_ok());
        assert!(validate_profile_name("analytics_ro-1.0").is_ok());
        assert!(validate_profile_name("").is_err());
        assert!(validate_profile_name("bad name").is_err());
        assert!(validate_profile_name("bad/name").is_err());
    }

    #[test]
    fn test_extract_and_inject_password_secret() {
        let raw =
            "postgresql://readonly:p%40ss%3Aword@db.example.com:5432/analytics?sslmode=require";
        let (sanitized, secret) = extract_url_secret(raw);
        assert_eq!(
            sanitized,
            format!(
                "postgresql://readonly:{SECRET_PLACEHOLDER}@db.example.com:5432/analytics?sslmode=require"
            )
        );
        assert_eq!(secret.as_deref(), Some("p@ss:word"));

        let resolved = inject_url_secret(&sanitized, secret.as_deref().unwrap());
        assert_eq!(resolved, raw);
    }

    #[test]
    fn test_extract_and_inject_query_token_secret() {
        let url = "https://example.test/db?port=123&token=";
        assert_eq!(extract_url_secret(url), (url.to_string(), None));
        let raw = "clickhouse://db.example.com:8443/default?access_token=tok_123&scheme=https";
        let (sanitized, secret) = extract_url_secret(raw);
        assert_eq!(
            sanitized,
            format!(
                "clickhouse://db.example.com:8443/default?access_token={SECRET_PLACEHOLDER}&scheme=https"
            )
        );
        assert_eq!(secret.as_deref(), Some("tok_123"));

        let resolved = inject_url_secret(&sanitized, "tok_123");
        assert_eq!(resolved, raw);
    }

    #[test]
    fn test_inject_without_placeholder_sets_password() {
        let sanitized = "postgresql://readonly@db.example.com:5432/app";
        let resolved = inject_url_secret(sanitized, "my-secret");
        assert_eq!(
            resolved,
            "postgresql://readonly:my-secret@db.example.com:5432/app"
        );
    }

    #[test]
    fn test_redact_url() {
        assert_eq!(
            redact_url("postgresql://user:supersecret@localhost:5432/app"),
            "postgresql://user:***@localhost:5432/app"
        );
        let placeholder_url = format!("postgresql://user:{SECRET_PLACEHOLDER}@localhost:5432/app");
        assert_eq!(redact_url(&placeholder_url), placeholder_url);
        assert_eq!(
            redact_url("clickhouse://localhost/db?access_token=abc123&scheme=https"),
            "clickhouse://localhost/db?access_token=***&scheme=https"
        );
        assert_eq!(redact_url("sqlite://app.db"), "sqlite://app.db");
    }

    #[test]
    fn test_profile_store_save_resolve_and_remove() -> Result<()> {
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();

        let saved = store.save(
            "analytics",
            Profile {
                url: "postgresql://analyst:topsecret@db.local:5432/warehouse".to_string(),
                description: Some("Read-only warehouse".to_string()),
                read_only: Some(true),
                sql_only: Some(true),
                limit: Some(250),
                timeout: Some("30s".to_string()),
                ..Default::default()
            },
            None,
            &keystore,
        )?;

        assert_eq!(
            saved.url,
            format!("postgresql://analyst:{SECRET_PLACEHOLDER}@db.local:5432/warehouse")
        );
        assert!(saved.has_secret);

        // Plaintext secret must never appear in profiles.toml on disk
        let raw_toml = read_to_string(store.profiles_file_path())?;
        assert!(!raw_toml.contains("topsecret"));
        assert!(raw_toml.contains(SECRET_PLACEHOLDER));

        // Secret is retrieved from OS keystore abstraction when resolving URL
        let loaded = store.get("analytics")?.expect("profile exists");
        let resolved_url = store.resolve_url("analytics", &loaded, &keystore)?;
        assert_eq!(
            resolved_url,
            "postgresql://analyst:topsecret@db.local:5432/warehouse"
        );

        // Removing the profile also removes its keystore secret
        assert!(store.remove("analytics", &keystore)?);
        assert!(store.get("analytics")?.is_none());
        assert_eq!(keystore.get_secret("analytics")?, None);
        Ok(())
    }

    #[test]
    fn test_profile_store_merges_rsql_toml_and_profiles_toml() -> Result<()> {
        let dir = TempDir::new()?;
        let main_toml = dir.path().join("rsql.toml");
        std::fs::write(
            &main_toml,
            r#"
[global]
bail_on_error = false

[profiles.from_main]
url = "sqlite://main.db"
read_only = true
"#,
        )?;

        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        store.save(
            "from_managed",
            Profile {
                url: "duckdb://".to_string(),
                ..Default::default()
            },
            None,
            &keystore,
        )?;

        let all = store.load_all()?;
        assert_eq!(all.len(), 2);
        assert_eq!(all["from_main"].url, "sqlite://main.db");
        assert_eq!(all["from_main"].read_only, Some(true));
        assert_eq!(all["from_managed"].url, "duckdb://");

        store.delete_secret("from_main", &keystore)?;
        assert!(!store.load_managed_profiles()?.contains_key("from_main"));
        assert_eq!(store.get("from_main")?.as_ref(), all.get("from_main"));
        Ok(())
    }

    #[test]
    fn test_profile_store_missing_secret_returns_error() -> Result<()> {
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();

        let profile = store.save(
            "needs_secret",
            Profile {
                url: format!("postgresql://user:{SECRET_PLACEHOLDER}@localhost/db"),
                ..Default::default()
            },
            None,
            &keystore,
        )?;
        let err = store
            .resolve_url("needs_secret", &profile, &keystore)
            .expect_err("expected missing secret error");
        assert!(err.to_string().contains("set-secret"));
        Ok(())
    }

    #[test]
    fn test_profile_edge_cases_and_errors() {
        // Placeholder already present or invalid URL in extract/inject/redact
        let placeholder = format!("postgresql://u:{SECRET_PLACEHOLDER}@host/db");
        assert_eq!(
            extract_url_secret(&placeholder),
            (placeholder.clone(), None)
        );
        assert_eq!(
            extract_url_secret("not-a-url"),
            ("not-a-url".to_string(), None)
        );
        assert_eq!(inject_url_secret("not-a-url", "sec"), "not-a-url");
        assert_eq!(redact_url("not-a-url"), "not-a-url");
        assert_eq!(
            redact_url("postgresql://u:pw@host:5432/db?a=1#frag"),
            "postgresql://u:***@host:5432/db?a=1#frag"
        );
        assert_eq!(
            redact_url("postgresql://:pw@host/db"),
            "postgresql://:***@host/db"
        );

        let dir = TempDir::new().unwrap();
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();

        // Removing non-existent profile returns false
        assert!(!store.remove("missing", &keystore).unwrap());
        // set_secret / delete_secret on missing profile fail
        assert!(store.set_secret("missing", "s", &keystore).is_err());
        assert!(store.delete_secret("missing", &keystore).is_err());

        // Profile with has_secret=true but no placeholder and missing secret in keystore falls back
        let p = Profile {
            url: "postgresql://u@host/db".to_string(),
            has_secret: true,
            ..Default::default()
        };
        assert_eq!(
            store.resolve_url("p", &p, &keystore).unwrap(),
            "postgresql://u@host/db"
        );

        // Save, set_secret, delete_secret on managed profile
        store
            .save(
                "managed",
                Profile {
                    url: "sqlite://a.db".to_string(),
                    ..Default::default()
                },
                None,
                &keystore,
            )
            .unwrap();
        store.set_secret("managed", "s1", &keystore).unwrap();
        assert_eq!(
            keystore.get_secret("managed").unwrap().as_deref(),
            Some("s1")
        );
        store.delete_secret("managed", &keystore).unwrap();
        assert_eq!(keystore.get_secret("managed").unwrap(), None);
    }

    #[test]
    fn test_profile_store_io_and_parse_errors() -> Result<()> {
        struct FailingWriter;

        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("write failed"))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let dir = TempDir::new()?;
        let keystore = MemoryKeystore::new();

        // create_dir_all error when config_dir is a regular file
        let file_as_dir = dir.path().join("not_a_dir");
        std::fs::write(&file_as_dir, "blocking file")?;
        let blocked_store = ProfileStore::new(&file_as_dir, "rsql");
        let err = blocked_store
            .write_managed_profiles(&BTreeMap::new())
            .expect_err("expected create_dir_all error");
        assert!(
            err.to_string()
                .contains("Failed to create configuration directory")
        );

        // open error and read error when profiles.toml is a directory
        let store = ProfileStore::new(dir.path(), "rsql");
        create_dir_all(store.profiles_file_path())?;
        let open_err = store
            .write_managed_profiles(&BTreeMap::new())
            .expect_err("expected open error");
        assert!(open_err.to_string().contains("Failed to open"));
        let read_err = store.load_all().expect_err("expected read error");
        assert!(read_err.to_string().contains("Failed to read profiles"));
        std::fs::remove_dir(store.profiles_file_path())?;

        // TOML parse error on malformed profiles.toml
        std::fs::write(store.profiles_file_path(), "not = [valid toml")?;
        let parse_err = store.load_all().expect_err("expected parse error");
        assert!(parse_err.to_string().contains("Failed to parse TOML"));
        std::fs::remove_file(store.profiles_file_path())?;

        // TOML serialize error when serializing an unsupported value
        let ser_err = serialize_profiles_toml(&()).expect_err("expected TOML serialize error");
        assert!(
            ser_err
                .to_string()
                .contains("Failed to serialize profiles to TOML")
        );

        // Write failure in write_profile_contents
        let mut failing_writer = FailingWriter;
        failing_writer.flush()?;
        let write_err = write_profile_contents(
            &mut failing_writer,
            &store.profiles_file_path(),
            b"profiles = {}",
        )
        .expect_err("expected write error");
        assert!(write_err.to_string().contains("Failed to write profiles"));

        // Verify store remains usable after error cases
        store.save(
            "ok",
            Profile {
                url: "sqlite://".to_string(),
                ..Default::default()
            },
            None,
            &keystore,
        )?;
        assert!(store.get("ok")?.is_some());
        Ok(())
    }
}
