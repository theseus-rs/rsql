//! Named connection profiles with OS keystore secret management.

use crate::keystore::SecretStore;
use crate::{Error, Result};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use rsql_driver::{has_ambiguous_url_credentials, is_sensitive_query_key};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{OpenOptions, create_dir_all, read_to_string};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use url::Url;

/// Placeholder substituted with the profile's OS keystore secret when connecting.
pub const SECRET_PLACEHOLDER: &str = "${secret}";

const PROFILES_FILE_NAME: &str = "profiles.toml";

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
#[derive(Clone, Default, Eq, PartialEq, Serialize, Deserialize)]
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

impl std::fmt::Debug for Profile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Profile")
            .field("url", &redact_url(&self.url))
            .field("description", &self.description)
            .field("format", &self.format)
            .field("header", &self.header)
            .field("footer", &self.footer)
            .field("limit", &self.limit)
            .field("max_cell_bytes", &self.max_cell_bytes)
            .field("bail_on_error", &self.bail_on_error)
            .field("read_only", &self.read_only)
            .field("sql_only", &self.sql_only)
            .field("timeout", &self.timeout)
            .field("has_secret", &self.has_secret)
            .finish()
    }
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

const MAX_URL_NESTING_DEPTH: usize = 4;

fn has_credential_delimiter(raw: &str) -> bool {
    raw.contains(['@', '?', ';', '='])
}

fn is_property_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    !bytes.is_empty()
        && bytes.iter().any(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b' '))
}

struct SecretExtractionState {
    has_placeholder: bool,
    extracted: Option<String>,
    modified: bool,
}

impl SecretExtractionState {
    fn record_secret(&mut self, value: String, context: &str) -> Result<()> {
        if self.has_placeholder {
            return Err(Error::Configuration(format!(
                "URL already contains '{SECRET_PLACEHOLDER}' alongside {context}; \
                 a profile can only store a single keystore secret"
            )));
        }
        if let Some(existing) = &self.extracted {
            if existing != &value {
                return Err(Error::Configuration(format!(
                    "URL contains multiple distinct secrets (including {context}); \
                     a profile can only store a single keystore secret"
                )));
            }
        } else {
            self.extracted = Some(value);
        }
        self.modified = true;
        Ok(())
    }
}

fn is_secret_placeholder(value: &str) -> bool {
    value == SECRET_PLACEHOLDER
        || percent_decode_str(value).decode_utf8_lossy() == SECRET_PLACEHOLDER
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn match_ascii_or_pct_byte(bytes: &[u8], pos: usize, expected: u8) -> Option<usize> {
    match bytes.get(pos).copied()? {
        b if b == expected => Some(pos + 1),
        b'%' => {
            let hi = hex_nibble(*bytes.get(pos + 1)?)?;
            let lo = hex_nibble(*bytes.get(pos + 2)?)?;
            ((hi << 4) | lo == expected).then_some(pos + 3)
        }
        _ => None,
    }
}

fn match_placeholder_at(bytes: &[u8], start: usize) -> Option<usize> {
    let mut pos = start;
    for &expected in SECRET_PLACEHOLDER.as_bytes() {
        pos = match_ascii_or_pct_byte(bytes, pos, expected)?;
    }
    Some(pos)
}

/// Replaces percent-encoded variants of `${secret}` (such as `$%7Bsecret%7D`, `%24%7Bsecret%7D`,
/// or `%24%7B%73ecret%7D`) with the canonical literal `${secret}`.
fn canonicalize_placeholder(input: &str) -> Cow<'_, str> {
    if !input.contains('%') {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out: Option<String> = None;
    let mut idx = 0;

    while idx < len {
        if let Some(end) = match_placeholder_at(bytes, idx) {
            let matched = input.get(idx..end).unwrap_or_default();
            if matched != SECRET_PLACEHOLDER {
                let buf = out.get_or_insert_with(|| {
                    let mut s = String::with_capacity(len);
                    s.push_str(input.get(..idx).unwrap_or_default());
                    s
                });
                buf.push_str(SECRET_PLACEHOLDER);
                idx = end;
                continue;
            }
        }

        if let Some(ch) = input.get(idx..).and_then(|s| s.chars().next()) {
            if let Some(buf) = out.as_mut() {
                buf.push(ch);
            }
            idx += ch.len_utf8();
        } else {
            break;
        }
    }

    out.map_or(Cow::Borrowed(input), Cow::Owned)
}

/// Returns `true` if `input` contains [`SECRET_PLACEHOLDER`] (in literal or percent-encoded form).
#[must_use]
pub fn has_secret_placeholder(input: &str) -> bool {
    canonicalize_placeholder(input).contains(SECRET_PLACEHOLDER)
}

const fn is_special_authority_scheme(scheme: &str) -> bool {
    scheme.eq_ignore_ascii_case("http")
        || scheme.eq_ignore_ascii_case("https")
        || scheme.eq_ignore_ascii_case("ws")
        || scheme.eq_ignore_ascii_case("wss")
        || scheme.eq_ignore_ascii_case("ftp")
}

const fn is_file_scheme(scheme: &str) -> bool {
    scheme.eq_ignore_ascii_case("file")
}

const fn is_special_scheme(scheme: &str) -> bool {
    is_special_authority_scheme(scheme) || is_file_scheme(scheme)
}

fn split_hierarchical_before_query<'a>(
    before_query: &'a str,
    parsed: &Url,
) -> (&'a str, Option<&'a str>, &'a str) {
    let scheme = parsed.scheme();
    let scheme_len = scheme.len();
    let Some(after_scheme) = before_query.get(scheme_len..) else {
        return (before_query, None, "");
    };
    let Some(after_colon) = after_scheme.strip_prefix(':') else {
        return (before_query, None, "");
    };

    if is_special_authority_scheme(scheme) {
        let slashes_len = after_colon
            .bytes()
            .take_while(|&b| matches!(b, b'/' | b'\\'))
            .count();
        let auth_start = scheme_len + 1 + slashes_len;
        let rest = before_query.get(auth_start..).unwrap_or_default();
        let auth_len = rest.find(['/', '\\']).unwrap_or(rest.len());
        let path_start = auth_start + auth_len;
        return (
            before_query.get(..path_start).unwrap_or(before_query),
            Some(rest.get(..auth_len).unwrap_or_default()),
            before_query.get(path_start..).unwrap_or_default(),
        );
    }

    if is_file_scheme(scheme) {
        let mut bytes = after_colon.bytes();
        let has_double_sep = matches!(bytes.next(), Some(b'/' | b'\\'))
            && matches!(bytes.next(), Some(b'/' | b'\\'));
        if has_double_sep {
            let auth_start = scheme_len + 3;
            let rest = before_query.get(auth_start..).unwrap_or_default();
            let rb = rest.as_bytes();
            let is_windows_drive = rb.first().is_some_and(u8::is_ascii_alphabetic)
                && matches!(rb.get(1), Some(b':' | b'|'))
                && rb.get(2).is_none_or(|&b| matches!(b, b'/' | b'\\'));
            if parsed.host_str().is_none() && is_windows_drive {
                return (
                    before_query.get(..auth_start).unwrap_or(before_query),
                    None,
                    rest,
                );
            }
            let auth_len = rest.find(['/', '\\']).unwrap_or(rest.len());
            let path_start = auth_start + auth_len;
            return (
                before_query.get(..path_start).unwrap_or(before_query),
                Some(rest.get(..auth_len).unwrap_or_default()),
                before_query.get(path_start..).unwrap_or_default(),
            );
        }
        let path_start = scheme_len + 1;
        return (
            before_query.get(..path_start).unwrap_or(before_query),
            None,
            before_query.get(path_start..).unwrap_or_default(),
        );
    }

    if let Some(rest) = after_colon.strip_prefix("//") {
        let auth_start = scheme_len + 3;
        let auth_len = rest.find('/').unwrap_or(rest.len());
        let path_start = auth_start + auth_len;
        (
            before_query.get(..path_start).unwrap_or(before_query),
            Some(rest.get(..auth_len).unwrap_or_default()),
            before_query.get(path_start..).unwrap_or_default(),
        )
    } else {
        let path_start = scheme_len + 1;
        (
            before_query.get(..path_start).unwrap_or(before_query),
            None,
            before_query.get(path_start..).unwrap_or_default(),
        )
    }
}

fn raw_hierarchical_authority_and_path<'a>(
    raw: &'a str,
    parsed: &Url,
) -> (Option<&'a str>, &'a str) {
    let trimmed = raw.trim();
    let before_frag = trimmed
        .split_once('#')
        .map_or(trimmed, |(before, _)| before);
    let before_query = before_frag
        .split_once('?')
        .map_or(before_frag, |(before, _)| before);
    let (_, authority, path) = split_hierarchical_before_query(before_query, parsed);
    (authority, path)
}

fn is_dot_path_segment(segment: &str) -> bool {
    segment == "."
        || segment == ".."
        || segment.eq_ignore_ascii_case("%2e")
        || segment.eq_ignore_ascii_case(".%2e")
        || segment.eq_ignore_ascii_case("%2e.")
        || segment.eq_ignore_ascii_case("%2e%2e")
}

fn path_has_dot_segment(path: &str, special_scheme: bool) -> bool {
    if special_scheme {
        path.split(['/', '\\']).any(is_dot_path_segment)
    } else {
        path.split('/').any(is_dot_path_segment)
    }
}

fn decode_query_component(raw: &str) -> String {
    if raw.contains('+') {
        percent_decode_str(&raw.replace('+', " "))
            .decode_utf8_lossy()
            .into_owned()
    } else {
        percent_decode_str(raw).decode_utf8_lossy().into_owned()
    }
}

fn is_file_path_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "sslkey"
            | "ssl_key"
            | "ssl-key"
            | "sslkeyfile"
            | "keyfile"
            | "passfile"
            | "pgpassfile"
            | "credentialsfile"
            | "privatekeyfile"
    ) || ["_file", "-file", ".file", "_path", "-path", ".path"]
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

fn is_redactable_query_key(scheme: &str, key: &str) -> bool {
    if scheme.eq_ignore_ascii_case("fwf") && key.eq_ignore_ascii_case("headers") {
        return false;
    }
    is_sensitive_query_key(key)
}

fn is_extractable_secret_key(scheme: &str, key: &str) -> bool {
    is_redactable_query_key(scheme, key) && !is_file_path_secret_key(key)
}

fn extract_semicolon_tail<'a>(
    scheme: &str,
    first: &str,
    tail: impl Iterator<Item = &'a str>,
    state: &mut SecretExtractionState,
    form_decode: bool,
    host_level: bool,
) -> Result<(String, bool)> {
    let mut modified = false;
    let mut out = first.to_string();
    for segment in tail {
        out.push(';');
        if let Some((key, value)) = segment.split_once('=') {
            let decoded_key = if form_decode {
                decode_query_component(key)
            } else {
                percent_decode_str(key).decode_utf8_lossy().into_owned()
            };
            let trimmed = decoded_key.trim();
            if is_property_key(trimmed)
                && is_extractable_secret_key(scheme, trimmed)
                && !value.is_empty()
                && !is_secret_placeholder(value)
            {
                let secret_val = if form_decode {
                    decode_query_component(value)
                } else {
                    value.to_string()
                };
                if !is_secret_placeholder(&secret_val) {
                    if !form_decode {
                        if host_level {
                            validate_host_semicolon_property_secret(&secret_val)?;
                        } else {
                            validate_semicolon_property_secret(&secret_val)?;
                        }
                    }
                    state.record_secret(secret_val, &format!("sensitive property '{trimmed}'"))?;
                    out.push_str(key);
                    out.push('=');
                    out.push_str(SECRET_PLACEHOLDER);
                    modified = true;
                    continue;
                }
            }
        }
        out.push_str(segment);
    }
    Ok((out, modified))
}

fn has_semicolon_property_tail(part: &str) -> bool {
    part.split(';').skip(1).any(|segment| {
        segment.split_once('=').is_some_and(|(key, _)| {
            let decoded_key = decode_query_component(key);
            is_property_key(decoded_key.trim())
        })
    })
}

fn leading_query_key_is_extractable(scheme: &str, part: &str) -> bool {
    part.split_once('=').is_some_and(|(raw_key, _)| {
        !raw_key.contains(';')
            && is_extractable_secret_key(scheme, decode_query_component(raw_key).trim())
    })
}

fn should_split_query_semicolons_for_extract(scheme: &str, part: &str) -> bool {
    part.contains(';')
        && !leading_query_key_is_extractable(scheme, part)
        && has_semicolon_property_tail(part)
}

fn leading_query_key_is_redactable(scheme: &str, part: &str) -> bool {
    part.split_once('=').is_some_and(|(raw_key, _)| {
        !raw_key.contains(';')
            && is_redactable_query_key(scheme, decode_query_component(raw_key).trim())
    })
}

fn should_split_query_semicolons_for_redact(scheme: &str, part: &str) -> bool {
    part.contains(';')
        && !leading_query_key_is_redactable(scheme, part)
        && has_semicolon_property_tail(part)
}

fn extract_query_param_secret(
    scheme: &str,
    part: &str,
    state: &mut SecretExtractionState,
) -> Result<(String, bool)> {
    if let Some((raw_key, raw_value)) = part.split_once('=') {
        let decoded_key = decode_query_component(raw_key);
        let trimmed_key = decoded_key.trim();
        if is_extractable_secret_key(scheme, trimmed_key) && !raw_value.is_empty() {
            let decoded_val = decode_query_component(raw_value);
            if !is_secret_placeholder(&decoded_val) && !is_secret_placeholder(raw_value) {
                state.record_secret(
                    decoded_val,
                    &format!("sensitive query parameter '{trimmed_key}'"),
                )?;
                return Ok((format!("{raw_key}={SECRET_PLACEHOLDER}"), true));
            }
        }
    }
    Ok((part.to_string(), false))
}

fn extract_query_secrets(
    parsed: &Url,
    state: &mut SecretExtractionState,
) -> Result<Option<String>> {
    let Some(raw_query) = parsed.query() else {
        return Ok(None);
    };
    let scheme = parsed.scheme();
    let mut modified = false;
    let mut parts = Vec::new();
    for part in raw_query.split('&') {
        if should_split_query_semicolons_for_extract(scheme, part) {
            let mut segments = part.split(';');
            let first = segments.next().unwrap_or_default();
            let (extracted_first, first_modified) =
                extract_query_param_secret(scheme, first, state)?;
            let (extracted_part, tail_modified) =
                extract_semicolon_tail(scheme, &extracted_first, segments, state, true, false)?;
            if first_modified || tail_modified {
                modified = true;
                parts.push(extracted_part);
                continue;
            }
        } else {
            let (extracted_part, part_modified) = extract_query_param_secret(scheme, part, state)?;
            if part_modified {
                modified = true;
                parts.push(extracted_part);
                continue;
            }
        }
        parts.push(part.to_string());
    }
    Ok(modified.then(|| parts.join("&")))
}

fn extract_opaque_from_parsed(
    parsed: &Url,
    raw: &str,
    state: &mut SecretExtractionState,
    depth: usize,
) -> Result<String> {
    let (raw_path, _, _) = split_opaque_components(raw, parsed.scheme().len());
    let mut segments = raw_path.split(';');
    let first = segments.next().unwrap_or_default();
    let prev_modified = state.modified;
    let first_sanitized = if first.contains(':') {
        match Url::parse(first) {
            Ok(inner) => extract_from_parsed(&inner, first, state, depth + 1)?,
            Err(_) if first.contains("://") || has_credential_delimiter(first) => {
                return Err(Error::Configuration(
                    "Nested URL could not be parsed safely; percent-encode special characters in credentials"
                        .to_string(),
                ));
            }
            Err(_) => first.to_string(),
        }
    } else if has_credential_delimiter(first) {
        return Err(Error::Configuration(
            "Opaque URL segment contains unparseable credential delimiters; percent-encode special characters or use a standard URL format"
                .to_string(),
        ));
    } else {
        first.to_string()
    };
    let first_modified = state.modified != prev_modified;

    let (new_path, tail_modified) = extract_semicolon_tail(
        parsed.scheme(),
        &first_sanitized,
        segments,
        state,
        false,
        false,
    )?;
    let query_override = extract_query_secrets(parsed, state)?;

    if !first_modified && !tail_modified && query_override.is_none() {
        return Ok(raw.to_string());
    }
    Ok(rebuild_url(
        parsed,
        None,
        None,
        Some(&new_path),
        query_override.as_deref(),
    ))
}

fn extract_from_parsed(
    parsed: &Url,
    raw: &str,
    state: &mut SecretExtractionState,
    depth: usize,
) -> Result<String> {
    if depth > MAX_URL_NESTING_DEPTH {
        return Err(Error::Configuration(
            "URL nesting depth exceeded while extracting secrets".to_string(),
        ));
    }
    if has_ambiguous_url_credentials(parsed, raw) {
        return Err(Error::Configuration(
            "URL could not be parsed safely; percent-encode special characters such as '#', '?', and '/' in credentials"
                .to_string(),
        ));
    }

    if parsed.cannot_be_a_base() {
        return extract_opaque_from_parsed(parsed, raw, state, depth);
    }

    let mut replace_password = false;
    if let Some(encoded_password) = parsed.password()
        && !encoded_password.is_empty()
    {
        let decoded = percent_decode_str(encoded_password)
            .decode_utf8_lossy()
            .into_owned();
        if decoded != SECRET_PLACEHOLDER {
            state.record_secret(decoded, "an embedded password")?;
            replace_password = true;
        }
    }

    let scheme = parsed.scheme();
    let (raw_authority, raw_path) = raw_hierarchical_authority_and_path(raw, parsed);
    let raw_host = raw_authority.map(|auth| auth.rsplit_once('@').map_or(auth, |(_, host)| host));
    let host_override = if parsed.host_str().is_some_and(|h| h.contains(';'))
        && let Some(host) = raw_host
        && host.contains(';')
        && !host.contains(['/', '\\'])
    {
        let mut segments = host.split(';');
        let first = segments.next().unwrap_or_default();
        let (new_host, tail_modified) =
            extract_semicolon_tail(scheme, first, segments, state, false, true)?;
        tail_modified.then_some(new_host)
    } else {
        None
    };
    let effective_path = if raw_path.is_empty() {
        parsed.path()
    } else {
        raw_path
    };
    let path_override = if effective_path.contains(';') {
        let mut segments = effective_path.split(';');
        let first = segments.next().unwrap_or_default();
        let (new_path, tail_modified) =
            extract_semicolon_tail(scheme, first, segments, state, false, false)?;
        tail_modified.then_some(new_path)
    } else {
        None
    };
    let query_override = extract_query_secrets(parsed, state)?;

    if !replace_password
        && host_override.is_none()
        && path_override.is_none()
        && query_override.is_none()
    {
        return Ok(raw.to_string());
    }

    Ok(rebuild_url(
        parsed,
        replace_password.then_some(SECRET_PLACEHOLDER),
        host_override.as_deref(),
        path_override.as_deref(),
        query_override.as_deref(),
    ))
}

/// Extracts an embedded password or sensitive query parameter from `raw_url`.
///
/// Returns `(sanitized_url, extracted_secret)` where any extracted secret is replaced by
/// [`SECRET_PLACEHOLDER`] so secrets are never written to disk in plaintext.
///
/// # Errors
///
/// Returns [`Error::Configuration`] if `raw_url` cannot be parsed safely while containing
/// credential delimiters, contains multiple distinct plaintext secrets, or combines
/// [`SECRET_PLACEHOLDER`] with an additional plaintext secret, since a profile stores a single
/// OS keystore secret.
pub fn extract_url_secret(raw_url: &str) -> Result<(String, Option<String>)> {
    if raw_url.bytes().any(|b| b.is_ascii_control()) {
        return Err(Error::Configuration(
            "URL cannot contain ASCII control characters (such as tabs or newlines)".to_string(),
        ));
    }
    let trimmed = raw_url.trim();
    let canonical = canonicalize_placeholder(trimmed);
    let Ok(parsed) = Url::parse(trimmed) else {
        if trimmed.contains("://")
            || has_credential_delimiter(trimmed)
            || canonical.contains(SECRET_PLACEHOLDER)
        {
            return Err(Error::Configuration(
                "URL could not be parsed safely; percent-encode special characters in credentials before saving a profile"
                    .to_string(),
            ));
        }
        return Ok((trimmed.to_string(), None));
    };

    let mut state = SecretExtractionState {
        has_placeholder: canonical.contains(SECRET_PLACEHOLDER),
        extracted: None,
        modified: false,
    };
    let sanitized = extract_from_parsed(&parsed, canonical.as_ref(), &mut state, 0)?;
    if state.has_placeholder {
        let mut slots = BTreeSet::new();
        collect_url_secret_slots(&parsed, canonical.as_ref(), 0, &mut slots)?;
    }
    if !state.modified {
        return Ok((canonical.into_owned(), None));
    }
    Ok((sanitized, state.extracted))
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum SecretSlot {
    Password,
    HostSemicolonProperty(String),
    PathSemicolonProperty(String),
    QueryParam(String),
    QuerySemicolonProperty(String),
}

fn invalid_placeholder_placement_error(location: &str) -> Error {
    Error::Configuration(format!(
        "URL places '{SECRET_PLACEHOLDER}' in non-credential {location}; \
         '{SECRET_PLACEHOLDER}' may only appear in a URL password, sensitive query parameter, \
         or sensitive semicolon property"
    ))
}

fn validate_semicolon_placeholder_key(
    scheme: &str,
    seg: &str,
    form_decode: bool,
    context: &str,
) -> Result<String> {
    let Some((raw_key, _raw_value)) = seg.split_once('=') else {
        return Err(invalid_placeholder_placement_error(context));
    };
    if raw_key.contains(SECRET_PLACEHOLDER) {
        return Err(invalid_placeholder_placement_error(&format!(
            "{context} key"
        )));
    }
    let decoded_key = if form_decode {
        decode_query_component(raw_key)
    } else {
        percent_decode_str(raw_key).decode_utf8_lossy().into_owned()
    };
    let trimmed = decoded_key.trim();
    if is_property_key(trimmed) && is_extractable_secret_key(scheme, trimmed) {
        Ok(trimmed.to_ascii_lowercase())
    } else {
        Err(invalid_placeholder_placement_error(&format!(
            "{context} '{trimmed}'"
        )))
    }
}

fn validate_query_param_placeholder_key<'a>(
    scheme: &str,
    part: &'a str,
) -> Result<(&'a str, &'a str, String)> {
    let Some((raw_key, raw_value)) = part.split_once('=') else {
        return Err(invalid_placeholder_placement_error("query parameter"));
    };
    if raw_key.contains(SECRET_PLACEHOLDER) {
        return Err(invalid_placeholder_placement_error("query parameter key"));
    }
    let decoded_key = decode_query_component(raw_key);
    let trimmed = decoded_key.trim();
    if is_extractable_secret_key(scheme, trimmed) {
        Ok((raw_key, raw_value, trimmed.to_ascii_lowercase()))
    } else {
        Err(invalid_placeholder_placement_error(&format!(
            "query parameter '{trimmed}'"
        )))
    }
}

fn collect_query_placeholder_slots(
    scheme: &str,
    raw_query: &str,
    slots: &mut BTreeSet<SecretSlot>,
) -> Result<()> {
    if !raw_query.contains(SECRET_PLACEHOLDER) {
        return Ok(());
    }
    for part in raw_query.split('&') {
        if !part.contains(SECRET_PLACEHOLDER) {
            continue;
        }
        if should_split_query_semicolons_for_extract(scheme, part) {
            let mut segs = part.split(';');
            let first = segs.next().unwrap_or_default();
            if first.contains(SECRET_PLACEHOLDER) {
                let (_, _, canonical_key) = validate_query_param_placeholder_key(scheme, first)?;
                slots.insert(SecretSlot::QueryParam(canonical_key));
            }
            for seg in segs {
                if seg.contains(SECRET_PLACEHOLDER) {
                    let canonical_key =
                        validate_semicolon_placeholder_key(scheme, seg, true, "query property")?;
                    slots.insert(SecretSlot::QuerySemicolonProperty(canonical_key));
                }
            }
        } else {
            let (_, _, canonical_key) = validate_query_param_placeholder_key(scheme, part)?;
            slots.insert(SecretSlot::QueryParam(canonical_key));
        }
    }
    Ok(())
}

fn collect_opaque_secret_slots(
    parsed: &Url,
    raw: &str,
    depth: usize,
    slots: &mut BTreeSet<SecretSlot>,
) -> Result<()> {
    let scheme = parsed.scheme();
    let (raw_path, raw_query, frag) = split_opaque_components(raw, scheme.len());
    if frag.is_some_and(|f| f.contains(SECRET_PLACEHOLDER)) {
        return Err(invalid_placeholder_placement_error("fragment"));
    }
    let mut segs = raw_path.split(';');
    let first = segs.next().unwrap_or_default();
    if first.contains(SECRET_PLACEHOLDER) {
        if first.contains(':') {
            let Ok(inner) = Url::parse(first) else {
                return Err(Error::Configuration(format!(
                    "Nested URL containing '{SECRET_PLACEHOLDER}' could not be parsed safely"
                )));
            };
            collect_url_secret_slots(&inner, first, depth + 1, slots)?;
        } else {
            return Err(invalid_placeholder_placement_error("opaque path"));
        }
    }
    for seg in segs {
        if seg.contains(SECRET_PLACEHOLDER) {
            let canonical_key =
                validate_semicolon_placeholder_key(scheme, seg, false, "opaque property")?;
            slots.insert(SecretSlot::PathSemicolonProperty(canonical_key));
        }
    }
    if let Some(q) = raw_query {
        collect_query_placeholder_slots(scheme, q, slots)?;
    }
    Ok(())
}

fn collect_hierarchical_head_secret_slots(
    scheme: &str,
    head: &str,
    authority: Option<&str>,
    slots: &mut BTreeSet<SecretSlot>,
) -> Result<()> {
    if !head.contains(SECRET_PLACEHOLDER) {
        return Ok(());
    }
    let Some(auth) = authority else {
        return Err(invalid_placeholder_placement_error("scheme"));
    };
    let prefix_len = head.len().saturating_sub(auth.len());
    if head
        .get(..prefix_len)
        .is_some_and(|prefix| prefix.contains(SECRET_PLACEHOLDER))
    {
        return Err(invalid_placeholder_placement_error("scheme"));
    }
    let (userinfo_opt, host_and_port) = match auth.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, auth),
    };
    if let Some(userinfo) = userinfo_opt
        && userinfo.contains(SECRET_PLACEHOLDER)
    {
        let Some((user, _pass)) = userinfo.split_once(':') else {
            return Err(invalid_placeholder_placement_error("username"));
        };
        if user.contains(SECRET_PLACEHOLDER) {
            return Err(invalid_placeholder_placement_error("username"));
        }
        slots.insert(SecretSlot::Password);
    }
    if host_and_port.contains(SECRET_PLACEHOLDER) {
        let mut segs = host_and_port.split(';');
        let host_name = segs.next().unwrap_or_default();
        if host_name.contains(SECRET_PLACEHOLDER) {
            return Err(invalid_placeholder_placement_error("host"));
        }
        for seg in segs {
            if seg.contains(SECRET_PLACEHOLDER) {
                let canonical_key =
                    validate_semicolon_placeholder_key(scheme, seg, false, "host property")?;
                slots.insert(SecretSlot::HostSemicolonProperty(canonical_key));
            }
        }
    }
    Ok(())
}

fn collect_url_secret_slots(
    parsed: &Url,
    raw: &str,
    depth: usize,
    slots: &mut BTreeSet<SecretSlot>,
) -> Result<()> {
    if !raw.contains(SECRET_PLACEHOLDER) {
        return Ok(());
    }
    if depth > MAX_URL_NESTING_DEPTH {
        return Err(Error::Configuration(
            "URL nesting depth exceeded while validating secret placeholder".to_string(),
        ));
    }
    if parsed.cannot_be_a_base() {
        return collect_opaque_secret_slots(parsed, raw, depth, slots);
    }

    let scheme = parsed.scheme();
    let (before_frag, frag) = match raw.split_once('#') {
        Some((before, f)) => (before, Some(f)),
        None => (raw, None),
    };
    if frag.is_some_and(|f| f.contains(SECRET_PLACEHOLDER)) {
        return Err(invalid_placeholder_placement_error("fragment"));
    }
    let (before_query, raw_query) = match before_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (before_frag, None),
    };
    let (head, authority, path) = split_hierarchical_before_query(before_query, parsed);
    collect_hierarchical_head_secret_slots(scheme, head, authority, slots)?;
    if path.contains(SECRET_PLACEHOLDER) {
        let mut segs = path.split(';');
        let base_path = segs.next().unwrap_or_default();
        if base_path.contains(SECRET_PLACEHOLDER) {
            return Err(invalid_placeholder_placement_error("path"));
        }
        for seg in segs {
            if seg.contains(SECRET_PLACEHOLDER) {
                let canonical_key =
                    validate_semicolon_placeholder_key(scheme, seg, false, "path property")?;
                slots.insert(SecretSlot::PathSemicolonProperty(canonical_key));
            }
        }
    }
    if let Some(q) = raw_query {
        collect_query_placeholder_slots(scheme, q, slots)?;
    }
    Ok(())
}

fn split_opaque_components(raw: &str, scheme_len: usize) -> (&str, Option<&str>, Option<&str>) {
    let rest = raw.get(scheme_len + 1..).unwrap_or_default();
    let (before_frag, frag) = match rest.split_once('#') {
        Some((before, f)) => (before, Some(f)),
        None => (rest, None),
    };
    let (raw_path, raw_query) = match before_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (before_frag, None),
    };
    (raw_path, raw_query, frag)
}

fn value_has_unclosed_brace(value: &str) -> bool {
    let trimmed = value.trim_start();
    if let Some(rest) = trimmed.strip_prefix('{') {
        let mut chars = rest.chars().peekable();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            if ch == '}' {
                if chars.peek() == Some(&'}') {
                    let _ = chars.next();
                } else {
                    if chars.any(|trailing| !trailing.is_whitespace()) {
                        return true;
                    }
                    closed = true;
                    break;
                }
            }
        }
        if !closed {
            return true;
        }
    }

    let mut depth: usize = 0;
    for ch in value.chars() {
        match ch {
            '{' => depth = depth.saturating_add(1),
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    depth > 0
}

fn validate_semicolon_property_secret(secret: &str) -> Result<()> {
    if secret
        .chars()
        .any(|ch| matches!(ch, ';' | '#' | '?' | '\\') || ch.is_control())
        || value_has_unclosed_brace(secret)
    {
        return Err(Error::Configuration(
            "Profile secret contains ';', '#', '?', '\\', unclosed '{', or control characters \
             that cannot be safely interpolated into a semicolon-delimited URL property"
                .to_string(),
        ));
    }
    Ok(())
}

fn inject_query_placeholder(scheme: &str, raw_query: &str, encoded: &str) -> Result<String> {
    if !raw_query.contains(SECRET_PLACEHOLDER) {
        return Ok(raw_query.to_string());
    }
    let mut parts = Vec::new();
    for part in raw_query.split('&') {
        if !part.contains(SECRET_PLACEHOLDER) {
            parts.push(part.to_string());
            continue;
        }
        if should_split_query_semicolons_for_extract(scheme, part) {
            let mut segs = part.split(';');
            let first = segs.next().unwrap_or_default();
            let mut built = if first.contains(SECRET_PLACEHOLDER) {
                let (k, v, _) = validate_query_param_placeholder_key(scheme, first)?;
                format!("{k}={}", v.replace(SECRET_PLACEHOLDER, encoded))
            } else {
                first.to_string()
            };
            for seg in segs {
                built.push(';');
                if seg.contains(SECRET_PLACEHOLDER) {
                    let _ =
                        validate_semicolon_placeholder_key(scheme, seg, true, "query property")?;
                    if let Some((k, v)) = seg.split_once('=') {
                        built.push_str(k);
                        built.push('=');
                        built.push_str(&v.replace(SECRET_PLACEHOLDER, encoded));
                    }
                } else {
                    built.push_str(seg);
                }
            }
            parts.push(built);
        } else {
            let (k, v, _) = validate_query_param_placeholder_key(scheme, part)?;
            parts.push(format!("{k}={}", v.replace(SECRET_PLACEHOLDER, encoded)));
        }
    }
    Ok(parts.join("&"))
}

#[derive(Clone, Copy)]
struct SemicolonInjectOptions<'a> {
    scheme: &'a str,
    secret: &'a str,
    encoded: &'a str,
    strict: bool,
    host_level: bool,
    context: &'a str,
}

fn inject_semicolon_tail_segments<'a>(
    first: &str,
    tail: impl Iterator<Item = &'a str>,
    opts: SemicolonInjectOptions<'_>,
) -> Result<String> {
    let mut result = first.to_string();
    for seg in tail {
        result.push(';');
        if seg.contains(SECRET_PLACEHOLDER) {
            let _ = validate_semicolon_placeholder_key(opts.scheme, seg, false, opts.context)?;
            let valid = if opts.host_level {
                validate_host_semicolon_property_secret(opts.secret)
            } else {
                validate_semicolon_property_secret(opts.secret)
            };
            let replacement = if valid.is_ok() {
                opts.secret
            } else if opts.strict {
                valid?;
                opts.secret
            } else {
                opts.encoded
            };
            if let Some((k, v)) = seg.split_once('=') {
                result.push_str(k);
                result.push('=');
                result.push_str(&v.replace(SECRET_PLACEHOLDER, replacement));
            }
        } else {
            result.push_str(seg);
        }
    }
    Ok(result)
}

fn inject_opaque_url_secret(
    sanitized_url: &str,
    scheme: &str,
    secret: &str,
    encoded: &str,
    depth: usize,
    strict: bool,
) -> Result<String> {
    let (raw_path, raw_query, frag) = split_opaque_components(sanitized_url, scheme.len());

    if sanitized_url.contains(SECRET_PLACEHOLDER) {
        if frag.is_some_and(|f| f.contains(SECRET_PLACEHOLDER)) {
            return Err(invalid_placeholder_placement_error("fragment"));
        }
        let mut segs = raw_path.split(';');
        let first = segs.next().unwrap_or_default();
        let first_injected = if first.contains(SECRET_PLACEHOLDER) {
            if first.contains(':') {
                inject_url_secret_inner(first, secret, depth + 1, strict)?
            } else {
                return Err(invalid_placeholder_placement_error("opaque path"));
            }
        } else {
            first.to_string()
        };

        let new_path = inject_semicolon_tail_segments(
            &first_injected,
            segs,
            SemicolonInjectOptions {
                scheme,
                secret,
                encoded,
                strict,
                host_level: false,
                context: "opaque property",
            },
        )?;

        let mut result = format!("{scheme}:{new_path}");
        if let Some(q) = raw_query {
            result.push('?');
            result.push_str(&inject_query_placeholder(scheme, q, encoded)?);
        }
        if let Some(f) = frag {
            result.push('#');
            result.push_str(f);
        }
        return Ok(result);
    }

    let (first, tail) = match raw_path.split_once(';') {
        Some((f, t)) => (f, Some(t)),
        None => (raw_path, None),
    };
    if first.contains(':') {
        let injected_first = inject_url_secret_inner(first, secret, depth + 1, strict)?;
        if injected_first != first {
            let mut result = format!("{scheme}:{injected_first}");
            if let Some(t) = tail {
                result.push(';');
                result.push_str(t);
            }
            if let Some(q) = raw_query {
                result.push('?');
                result.push_str(q);
            }
            if let Some(f) = frag {
                result.push('#');
                result.push_str(f);
            }
            return Ok(result);
        }
    }
    Ok(sanitized_url.to_string())
}

fn validate_host_semicolon_property_secret(secret: &str) -> Result<()> {
    validate_semicolon_property_secret(secret)?;
    if secret.chars().any(|ch| {
        matches!(
            ch,
            '/' | '@' | ':' | ' ' | '<' | '>' | '[' | '\\' | ']' | '^' | '|'
        )
    }) {
        return Err(Error::Configuration(
            "Profile secret contains forbidden host characters ('/', '@', ':', ' ', '<', '>', \
             '[', '\\', ']', '^', or '|') that cannot be safely interpolated into a host-level \
             semicolon-delimited URL property"
                .to_string(),
        ));
    }
    Ok(())
}

fn inject_hierarchical_head_placeholder(
    scheme: &str,
    head: &str,
    authority: Option<&str>,
    secret: &str,
    encoded: &str,
    strict: bool,
) -> Result<String> {
    if !head.contains(SECRET_PLACEHOLDER) {
        return Ok(head.to_string());
    }
    let Some(auth) = authority else {
        return Err(invalid_placeholder_placement_error("scheme"));
    };
    let prefix_len = head.len().saturating_sub(auth.len());
    let prefix = head.get(..prefix_len).unwrap_or_default();
    if prefix.contains(SECRET_PLACEHOLDER) {
        return Err(invalid_placeholder_placement_error("scheme"));
    }

    let (userinfo_opt, host_and_port) = match auth.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, auth),
    };

    let mut result = String::with_capacity(head.len() + encoded.len());
    result.push_str(prefix);

    if let Some(userinfo) = userinfo_opt {
        if userinfo.contains(SECRET_PLACEHOLDER) {
            let Some((user, pass)) = userinfo.split_once(':') else {
                return Err(invalid_placeholder_placement_error("username"));
            };
            if user.contains(SECRET_PLACEHOLDER) {
                return Err(invalid_placeholder_placement_error("username"));
            }
            result.push_str(user);
            result.push(':');
            result.push_str(&pass.replace(SECRET_PLACEHOLDER, encoded));
        } else {
            result.push_str(userinfo);
        }
        result.push('@');
    }

    if host_and_port.contains(SECRET_PLACEHOLDER) {
        let mut segs = host_and_port.split(';');
        let host_name = segs.next().unwrap_or_default();
        if host_name.contains(SECRET_PLACEHOLDER) {
            return Err(invalid_placeholder_placement_error("host"));
        }
        result.push_str(&inject_semicolon_tail_segments(
            host_name,
            segs,
            SemicolonInjectOptions {
                scheme,
                secret,
                encoded,
                strict,
                host_level: true,
                context: "host property",
            },
        )?);
    } else {
        result.push_str(host_and_port);
    }

    Ok(result)
}

fn inject_hierarchical_placeholder(
    sanitized_url: &str,
    parsed: &Url,
    secret: &str,
    encoded: &str,
    strict: bool,
) -> Result<String> {
    let scheme = parsed.scheme();
    let (before_frag, frag) = match sanitized_url.split_once('#') {
        Some((before, f)) => (before, Some(f)),
        None => (sanitized_url, None),
    };
    if frag.is_some_and(|f| f.contains(SECRET_PLACEHOLDER)) {
        return Err(invalid_placeholder_placement_error("fragment"));
    }
    let (before_query, raw_query) = match before_frag.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (before_frag, None),
    };

    let (head, authority, path) = split_hierarchical_before_query(before_query, parsed);
    let mut result =
        inject_hierarchical_head_placeholder(scheme, head, authority, secret, encoded, strict)?;

    if path.contains(SECRET_PLACEHOLDER) {
        let mut segs = path.split(';');
        let base_path = segs.next().unwrap_or_default();
        if base_path.contains(SECRET_PLACEHOLDER) {
            return Err(invalid_placeholder_placement_error("path"));
        }
        result.push_str(&inject_semicolon_tail_segments(
            base_path,
            segs,
            SemicolonInjectOptions {
                scheme,
                secret,
                encoded,
                strict,
                host_level: false,
                context: "path property",
            },
        )?);
    } else {
        result.push_str(path);
    }

    if let Some(q) = raw_query {
        result.push('?');
        result.push_str(&inject_query_placeholder(scheme, q, encoded)?);
    }
    if let Some(f) = frag {
        result.push('#');
        result.push_str(f);
    }
    Ok(result)
}

fn inject_url_secret_inner(
    sanitized_url: &str,
    secret: &str,
    depth: usize,
    strict: bool,
) -> Result<String> {
    if depth > MAX_URL_NESTING_DEPTH {
        if strict || has_secret_placeholder(sanitized_url) {
            return Err(Error::Configuration(
                "URL nesting depth exceeded while injecting secret".to_string(),
            ));
        }
        return Ok(sanitized_url.to_string());
    }
    if sanitized_url.bytes().any(|b| b.is_ascii_control()) {
        if strict {
            return Err(Error::Configuration(
                "Profile URL cannot contain ASCII control characters".to_string(),
            ));
        }
        return Ok(sanitized_url.to_string());
    }
    let trimmed = sanitized_url.trim();
    let canonical = canonicalize_placeholder(trimmed);
    let sanitized_url = canonical.as_ref();
    let encoded = utf8_percent_encode(secret, CREDENTIAL_ENCODE_SET).to_string();

    if let Ok(mut parsed) = Url::parse(sanitized_url) {
        if has_ambiguous_url_credentials(&parsed, sanitized_url) {
            if strict {
                return Err(Error::Configuration(
                    "URL could not be parsed safely; percent-encode special characters such as '#', '?', and '/' in credentials"
                        .to_string(),
                ));
            }
            return Ok(sanitized_url.to_string());
        }
        if parsed.cannot_be_a_base() {
            return inject_opaque_url_secret(
                sanitized_url,
                parsed.scheme(),
                secret,
                &encoded,
                depth,
                strict,
            );
        }
        if sanitized_url.contains(SECRET_PLACEHOLDER) {
            return inject_hierarchical_placeholder(
                sanitized_url,
                &parsed,
                secret,
                &encoded,
                strict,
            );
        }
        if parsed.has_host() && parsed.set_password(Some(&encoded)).is_ok() {
            return Ok(parsed.into());
        }
        return Ok(sanitized_url.to_string());
    }

    if sanitized_url.contains(SECRET_PLACEHOLDER) {
        return Err(Error::Configuration(format!(
            "URL containing '{SECRET_PLACEHOLDER}' could not be parsed safely"
        )));
    }

    Ok(sanitized_url.to_string())
}

/// Injects `secret` into `sanitized_url` in memory, rejecting unsafe delimiter characters.
///
/// Rejects `;`, `#`, `?`, `\`, and control characters when interpolating into semicolon-delimited
/// `JDBC`/`H2` properties (and WHATWG forbidden host characters in host-level properties) so a
/// secret cannot inject additional properties, escape delimiters, or produce malformed URLs.
///
/// # Errors
///
/// Returns [`Error::Configuration`] when interpolating a secret containing unsafe delimiter,
/// escape, forbidden host, or control characters into a semicolon-delimited property segment.
pub fn try_inject_url_secret(sanitized_url: &str, secret: &str) -> Result<String> {
    inject_url_secret_inner(sanitized_url, secret, 0, true)
}

/// Injects `secret` into `sanitized_url` in memory for establishing a connection.
///
/// If `sanitized_url` contains [`SECRET_PLACEHOLDER`], the placeholder is replaced with a
/// percent-encoded form of `secret` in URL userinfo and query parameters, or raw `secret` in
/// semicolon-delimited `JDBC`/`H2` properties (falling back to percent-encoding if `secret`
/// contains `;`, `#`, `?`, `\`, forbidden host characters, or control characters). Otherwise, if
/// the URL (or nested `JDBC` sub-URL) parses with a host component, `secret` is assigned as the
/// URL password.
#[must_use]
pub fn inject_url_secret(sanitized_url: &str, secret: &str) -> String {
    inject_url_secret_inner(sanitized_url, secret, 0, false)
        .unwrap_or_else(|_| sanitized_url.to_string())
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum ParamSource {
    Host,
    Path,
    Query,
}

#[derive(Eq, PartialEq)]
enum TargetLocation {
    Hierarchical {
        host: Option<String>,
        port: Option<u16>,
        username: String,
        path: Option<String>,
    },
    Opaque {
        target: String,
    },
    Nested {
        inner: Box<UrlTargetIdentity>,
    },
}

type TargetParams = BTreeMap<(ParamSource, String), Vec<Option<String>>>;

#[derive(Eq, PartialEq)]
struct UrlTargetIdentity {
    scheme: String,
    location: TargetLocation,
    fragment: Option<String>,
    params: TargetParams,
    secret_slots: BTreeSet<SecretSlot>,
}

impl UrlTargetIdentity {
    fn has_host(&self) -> bool {
        match &self.location {
            TargetLocation::Hierarchical { host, .. } => host.is_some(),
            TargetLocation::Opaque { .. } => false,
            TargetLocation::Nested { inner } => inner.has_host(),
        }
    }
}

fn scheme_allows_database_path_change(scheme: &str) -> bool {
    matches!(
        scheme,
        "postgres"
            | "postgresql"
            | "cockroachdb"
            | "redshift"
            | "mysql"
            | "mariadb"
            | "sqlserver"
            | "mssql"
    )
}

fn collect_exact_param(segment: &str, source: ParamSource, params: &mut TargetParams) {
    let (raw_key, raw_val) = match segment.split_once('=') {
        Some((k, v)) => (k, Some(v)),
        None => (segment, None),
    };
    params
        .entry((source, raw_key.to_string()))
        .or_default()
        .push(raw_val.map(str::to_string));
}

fn collect_decoded_path_param(segment: &str, params: &mut TargetParams) {
    let (raw_key, raw_val) = match segment.split_once('=') {
        Some((k, v)) => (k, Some(v)),
        None => (segment, None),
    };
    let key = percent_decode_str(raw_key).decode_utf8_lossy().into_owned();
    let val = raw_val.map(|v| percent_decode_str(v).decode_utf8_lossy().into_owned());
    params
        .entry((ParamSource::Path, key))
        .or_default()
        .push(val);
}

fn collect_canonical_params<'a>(
    segments: impl Iterator<Item = &'a str>,
    source: ParamSource,
    params: &mut TargetParams,
) {
    for segment in segments {
        if segment.is_empty() {
            continue;
        }
        collect_exact_param(segment, source, params);
    }
}

fn collect_canonical_query_params(raw_query: &str, params: &mut TargetParams) {
    collect_canonical_params(raw_query.split('&'), ParamSource::Query, params);
}

fn extract_hierarchical_path_identity<'a>(
    raw: &'a str,
    parsed: &'a Url,
    scheme: &str,
    params: &mut TargetParams,
) -> Option<&'a str> {
    let (_, raw_path) = raw_hierarchical_authority_and_path(raw, parsed);
    if path_has_dot_segment(raw_path, is_special_scheme(scheme)) {
        return None;
    }
    let effective_path = if raw_path.is_empty() {
        parsed.path()
    } else {
        raw_path
    };
    let mut raw_path_segments = effective_path.split(';');
    let base_path = raw_path_segments.next().unwrap_or_default();
    let mut raw_path_exact = TargetParams::new();
    let mut raw_path_decoded = TargetParams::new();
    for segment in raw_path_segments {
        if segment.is_empty() {
            continue;
        }
        collect_exact_param(segment, ParamSource::Path, &mut raw_path_exact);
        collect_decoded_path_param(segment, &mut raw_path_decoded);
    }

    let mut parsed_path_segments = parsed.path().split(';');
    let _ = parsed_path_segments.next();
    let mut parsed_path_decoded = TargetParams::new();
    for segment in parsed_path_segments {
        if segment.is_empty() {
            continue;
        }
        collect_decoded_path_param(segment, &mut parsed_path_decoded);
    }
    if raw_path_decoded != parsed_path_decoded {
        return None;
    }
    params.extend(raw_path_exact);
    Some(base_path)
}

fn extract_url_target_identity_inner(raw: &str, depth: usize) -> Option<UrlTargetIdentity> {
    if depth > MAX_URL_NESTING_DEPTH {
        return None;
    }
    let parsed = Url::parse(raw).ok()?;
    if has_ambiguous_url_credentials(&parsed, raw) {
        return None;
    }
    let scheme = parsed.scheme().to_ascii_lowercase();
    let fragment = parsed.fragment().map(str::to_string);
    let mut params = BTreeMap::new();

    if parsed.cannot_be_a_base() {
        let (raw_path, raw_query, _) = split_opaque_components(raw, parsed.scheme().len());
        let mut segments = raw_path.split(';');
        let first = segments.next().unwrap_or_default();
        let location = if first.contains(':') {
            match Url::parse(first) {
                Ok(_) => TargetLocation::Nested {
                    inner: Box::new(extract_url_target_identity_inner(first, depth + 1)?),
                },
                Err(_) if first.contains("://") || has_credential_delimiter(first) => {
                    return None;
                }
                Err(_) => TargetLocation::Opaque {
                    target: first.to_string(),
                },
            }
        } else if has_credential_delimiter(first) {
            return None;
        } else {
            TargetLocation::Opaque {
                target: first.to_string(),
            }
        };
        collect_canonical_params(segments, ParamSource::Path, &mut params);
        if let Some(q) = raw_query {
            collect_canonical_query_params(q, &mut params);
        }
        return Some(UrlTargetIdentity {
            scheme,
            location,
            fragment,
            params,
            secret_slots: BTreeSet::new(),
        });
    }

    let host = parsed.host_str().map(|raw_host| {
        let mut host_segments = raw_host.split(';');
        let host_name = host_segments
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        collect_canonical_params(host_segments, ParamSource::Host, &mut params);
        host_name
    });
    let base_path = extract_hierarchical_path_identity(raw, &parsed, &scheme, &mut params)?;
    if let Some(raw_query) = parsed.query() {
        collect_canonical_query_params(raw_query, &mut params);
    }
    let username = percent_decode_str(parsed.username())
        .decode_utf8_lossy()
        .into_owned();
    let path = if host.is_some() && scheme_allows_database_path_change(&scheme) {
        None
    } else {
        Some(base_path.to_string())
    };
    Some(UrlTargetIdentity {
        scheme,
        location: TargetLocation::Hierarchical {
            host,
            port: parsed.port_or_known_default(),
            username,
            path,
        },
        fragment,
        params,
        secret_slots: BTreeSet::new(),
    })
}

fn extract_url_target_identity(url: &str) -> Option<UrlTargetIdentity> {
    if url.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    let canonical = canonicalize_placeholder(url.trim());
    let trimmed = canonical.as_ref();
    let parsed = Url::parse(trimmed).ok()?;
    if has_ambiguous_url_credentials(&parsed, trimmed) {
        return None;
    }
    let mut secret_slots = BTreeSet::new();
    collect_url_secret_slots(&parsed, trimmed, 0, &mut secret_slots).ok()?;
    let mut identity = extract_url_target_identity_inner(trimmed, 0)?;
    if secret_slots.is_empty() && identity.has_host() {
        secret_slots.insert(SecretSlot::Password);
    }
    identity.secret_slots = secret_slots;
    Some(identity)
}

/// Returns `true` if updating a profile from `previous_url` to `new_url` should preserve an
/// existing keystore secret.
///
/// Preserves the secret only when `new_url` targets the exact same scheme, target location
/// (host/port/username, opaque/JDBC target, and path for non-RDBMS or hostless URLs),
/// query/semicolon parameters, fragment, and credential placeholder slots as `previous_url`,
/// preventing confused-deputy secret exfiltration across hosts, paths, schemes, ports, users, or
/// connection/TLS parameter overrides.
#[must_use]
pub fn url_preserves_secret_target(previous_url: &str, new_url: &str) -> bool {
    match (
        extract_url_target_identity(previous_url),
        extract_url_target_identity(new_url),
    ) {
        (Some(prev), Some(next)) => prev == next,
        _ => false,
    }
}

fn redact_semicolon_tail<'a>(
    scheme: &str,
    first: &str,
    tail: impl Iterator<Item = &'a str>,
    form_decode: bool,
) -> (String, bool) {
    let mut modified = false;
    let mut out = first.to_string();
    for segment in tail {
        out.push(';');
        if let Some((key, value)) = segment.split_once('=') {
            let decoded_key = if form_decode {
                decode_query_component(key)
            } else {
                percent_decode_str(key).decode_utf8_lossy().into_owned()
            };
            let trimmed = decoded_key.trim();
            if is_property_key(trimmed)
                && is_redactable_query_key(scheme, trimmed)
                && !value.is_empty()
                && !is_secret_placeholder(value)
                && !(form_decode && is_secret_placeholder(&decode_query_component(value)))
            {
                out.push_str(key);
                out.push_str("=***");
                modified = true;
                continue;
            }
        }
        out.push_str(segment);
    }
    (out, modified)
}

fn redact_query_param(scheme: &str, part: &str) -> (String, bool) {
    if let Some((raw_key, raw_value)) = part.split_once('=') {
        let decoded_key = decode_query_component(raw_key);
        if is_redactable_query_key(scheme, decoded_key.trim())
            && !raw_value.is_empty()
            && !is_secret_placeholder(raw_value)
            && !is_secret_placeholder(&decode_query_component(raw_value))
        {
            return (format!("{decoded_key}=***"), true);
        }
    }
    (part.to_string(), false)
}

fn redact_query_pairs(parsed: &Url) -> Option<String> {
    let raw_query = parsed.query()?;
    let scheme = parsed.scheme();
    let mut modified = false;
    let mut parts = Vec::new();
    for part in raw_query.split('&') {
        if should_split_query_semicolons_for_redact(scheme, part) {
            let mut segments = part.split(';');
            let first = segments.next().unwrap_or_default();
            let (redacted_first, first_modified) = redact_query_param(scheme, first);
            let (redacted_part, tail_modified) =
                redact_semicolon_tail(scheme, &redacted_first, segments, true);
            if first_modified || tail_modified {
                modified = true;
                parts.push(redacted_part);
                continue;
            }
        } else {
            let (redacted_part, part_modified) = redact_query_param(scheme, part);
            if part_modified {
                modified = true;
                parts.push(redacted_part);
                continue;
            }
        }
        parts.push(part.to_string());
    }
    modified.then(|| parts.join("&"))
}

fn redact_semicolon_component(scheme: &str, component: &str) -> Option<String> {
    if !component.contains(';') {
        return None;
    }
    let mut segments = component.split(';');
    let first = segments.next().unwrap_or_default();
    let (new_component, tail_modified) = redact_semicolon_tail(scheme, first, segments, false);
    tail_modified.then_some(new_component)
}

fn redact_url_inner(raw_url: &str, depth: usize) -> core::result::Result<Option<String>, ()> {
    if depth > MAX_URL_NESTING_DEPTH {
        return if has_credential_delimiter(raw_url) {
            Err(())
        } else {
            Ok(None)
        };
    }

    if raw_url.bytes().any(|b| b.is_ascii_control()) {
        return if raw_url.contains("://") || has_credential_delimiter(raw_url) {
            Err(())
        } else {
            Ok(None)
        };
    }

    let trimmed = raw_url.trim();
    let Ok(parsed) = Url::parse(trimmed) else {
        return if trimmed.contains("://") || has_credential_delimiter(trimmed) {
            Err(())
        } else {
            Ok(None)
        };
    };

    if has_ambiguous_url_credentials(&parsed, trimmed) {
        return Err(());
    }

    let scheme = parsed.scheme();

    if parsed.cannot_be_a_base() {
        let mut segments = parsed.path().split(';');
        let first = segments.next().unwrap_or_default();
        let (first_redacted, first_modified) = if first.contains(':') {
            match redact_url_inner(first, depth + 1)? {
                Some(redacted) => (redacted, true),
                None => (first.to_string(), false),
            }
        } else if has_credential_delimiter(first) {
            return Err(());
        } else {
            (first.to_string(), false)
        };
        let (new_path, tail_modified) =
            redact_semicolon_tail(scheme, &first_redacted, segments, false);
        let query_override = redact_query_pairs(&parsed);

        if !first_modified && !tail_modified && query_override.is_none() {
            return Ok(None);
        }
        return Ok(Some(rebuild_url(
            &parsed,
            None,
            None,
            Some(&new_path),
            query_override.as_deref(),
        )));
    }

    let redact_password = parsed.password().is_some_and(|password| {
        !password.is_empty()
            && percent_decode_str(password).decode_utf8_lossy() != SECRET_PLACEHOLDER
    });
    let (raw_authority, raw_path) = raw_hierarchical_authority_and_path(trimmed, &parsed);
    let raw_host = raw_authority
        .map(|auth| auth.rsplit_once('@').map_or(auth, |(_, host)| host))
        .or_else(|| parsed.host_str());
    let host_override = if parsed.host_str().is_some_and(|h| h.contains(';'))
        && let Some(host) = raw_host
        && !host.contains(['/', '\\'])
    {
        redact_semicolon_component(scheme, host)
    } else {
        None
    };
    let effective_path = if raw_path.is_empty() {
        parsed.path()
    } else {
        raw_path
    };
    let path_override = redact_semicolon_component(scheme, effective_path);
    let query_override = redact_query_pairs(&parsed);

    if !redact_password
        && host_override.is_none()
        && path_override.is_none()
        && query_override.is_none()
    {
        return Ok(None);
    }

    Ok(Some(rebuild_url(
        &parsed,
        redact_password.then_some("***"),
        host_override.as_deref(),
        path_override.as_deref(),
        query_override.as_deref(),
    )))
}

/// Returns a display-safe version of `raw_url` with passwords and sensitive query parameters
/// redacted.
#[must_use]
pub fn redact_url(raw_url: &str) -> String {
    match redact_url_inner(raw_url, 0) {
        Ok(Some(redacted)) => redacted,
        Ok(None) => raw_url.to_string(),
        Err(()) => "<redacted-url>".to_string(),
    }
}

fn rebuild_url(
    parsed: &Url,
    password_override: Option<&str>,
    host_override: Option<&str>,
    path_override: Option<&str>,
    query_override: Option<&str>,
) -> String {
    let has_authority = !parsed.cannot_be_a_base()
        && parsed
            .as_str()
            .get(parsed.scheme().len()..)
            .is_some_and(|rest| rest.starts_with("://"));
    let mut result = if has_authority {
        let mut base = format!("{}://", parsed.scheme());
        let password = password_override.or_else(|| parsed.password());
        if !parsed.username().is_empty() || password.is_some() {
            base.push_str(parsed.username());
            if let Some(pw) = password {
                base.push(':');
                base.push_str(pw);
            }
            base.push('@');
        }
        if let Some(host) = host_override.or_else(|| parsed.host_str()) {
            base.push_str(host);
        }
        if let Some(port) = parsed.port() {
            base.push(':');
            base.push_str(&port.to_string());
        }
        base
    } else {
        format!("{}:", parsed.scheme())
    };
    let path = path_override.unwrap_or_else(|| parsed.path());
    if has_authority && !path.is_empty() {
        if let Some(rest) = path.strip_prefix('\\')
            && is_special_scheme(parsed.scheme())
        {
            result.push('/');
            result.push_str(rest);
        } else {
            if !path.starts_with('/') {
                result.push('/');
            }
            result.push_str(path);
        }
    } else {
        result.push_str(path);
    }
    if let Some(query) = query_override.or_else(|| parsed.query()) {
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
    /// [`SECRET_PLACEHOLDER`] before writing to disk. When no secret is supplied, an existing
    /// keystore secret is preserved only if [`url_preserves_secret_target`] holds; otherwise,
    /// binding [`SECRET_PLACEHOLDER`] to an existing/orphaned keystore secret is refused and any
    /// stale keystore secret is deleted (rolling back `profiles.toml` on failure).
    ///
    /// # Errors
    ///
    /// Returns an error if the name is invalid, target-preservation or secret validation fails,
    /// keystore access fails, or the file cannot be written.
    pub fn save(
        &self,
        name: &str,
        mut profile: Profile,
        explicit_secret: Option<&str>,
        keystore: &dyn SecretStore,
    ) -> Result<Profile> {
        validate_profile_name(name)?;

        let (sanitized_url, extracted_secret) = extract_url_secret(&profile.url)?;
        if explicit_secret.is_some() && extracted_secret.is_some() {
            return Err(Error::Configuration(format!(
                "Profile URL contains an embedded secret alongside an explicit secret; \
                 remove the embedded secret from the URL (or use '{SECRET_PLACEHOLDER}') \
                 or omit the explicit secret"
            )));
        }
        profile.url = sanitized_url;

        // Validate/load existing profiles before mutating the OS keystore so corrupt TOML does not
        // leave orphaned keystore secrets.
        let existing = self.load_all()?.remove(name);
        let managed_existed = self.profiles_file_path().exists();
        let mut managed = self.load_managed_profiles()?;
        let previous_managed = managed.clone();

        let secret_to_store = explicit_secret.or(extracted_secret.as_deref());
        let mut delete_stale_secret = false;
        let previous_secret = if let Some(secret) = secret_to_store {
            try_inject_url_secret(&profile.url, secret)?;
            let prev = keystore.get_secret(name)?;
            keystore.set_secret(name, secret)?;
            profile.has_secret = true;
            prev
        } else {
            delete_stale_secret =
                Self::resolve_save_without_secret(name, &mut profile, existing.as_ref(), keystore)?;
            None
        };

        managed.insert(name.to_string(), profile.clone());
        if let Err(write_err) = self.write_managed_profiles(&managed) {
            if secret_to_store.is_some() {
                rollback_keystore_secret(keystore, name, previous_secret.as_deref());
            }
            return Err(write_err);
        }

        if delete_stale_secret && let Err(delete_err) = keystore.delete_secret(name) {
            self.rollback_managed_profiles(managed_existed, &previous_managed);
            return Err(delete_err);
        }

        Ok(profile)
    }

    fn resolve_save_without_secret(
        name: &str,
        profile: &mut Profile,
        existing: Option<&Profile>,
        keystore: &dyn SecretStore,
    ) -> Result<bool> {
        let new_has_placeholder = has_secret_placeholder(&profile.url);
        let existing_had_secret =
            existing.is_some_and(|prev| prev.has_secret || has_secret_placeholder(&prev.url));
        let preserve_existing = existing.is_some_and(|prev| {
            (prev.has_secret || has_secret_placeholder(&prev.url))
                && url_preserves_secret_target(&prev.url, &profile.url)
        });

        if preserve_existing {
            let existing_has_flag = existing.is_some_and(|prev| prev.has_secret);
            profile.has_secret = if existing_has_flag {
                true
            } else {
                keystore.get_secret(name)?.is_some()
            };
            return Ok(false);
        }

        if new_has_placeholder {
            if existing_had_secret {
                return Err(Error::Configuration(format!(
                    "Refusing to preserve keystore secret for profile '{name}' across a URL \
                     target change; re-supply the secret explicitly (for example, with --secret \
                     or --secret-stdin)"
                )));
            }
            if keystore.get_secret(name)?.is_some() {
                return Err(Error::Configuration(format!(
                    "Refusing to bind an existing keystore secret for profile '{name}' to \
                     '{SECRET_PLACEHOLDER}' without an explicit secret; supply the secret \
                     explicitly (for example, with --secret or --secret-stdin) or remove the \
                     existing keystore secret first"
                )));
            }
        }

        profile.has_secret = false;
        Ok(existing_had_secret)
    }

    fn rollback_managed_profiles(
        &self,
        previously_existed: bool,
        previous: &BTreeMap<String, Profile>,
    ) {
        if previously_existed {
            drop(self.write_managed_profiles(previous));
        } else {
            drop(std::fs::remove_file(self.profiles_file_path()));
        }
    }

    /// Removes a profile from `profiles.toml` and deletes its secret from `keystore`.
    ///
    /// Returns `Ok(true)` if the profile existed in `profiles.toml`, or `Ok(false)` if it was not
    /// present. If keystore deletion fails, `profiles.toml` is restored to its previous contents.
    ///
    /// # Errors
    ///
    /// Returns an error if the name is invalid, keystore deletion fails, or the file cannot be
    /// updated.
    pub fn remove(&self, name: &str, keystore: &dyn SecretStore) -> Result<bool> {
        validate_profile_name(name)?;
        let mut managed = self.load_managed_profiles()?;
        let Some(previous_profile) = managed.remove(name) else {
            return Ok(false);
        };
        self.write_managed_profiles(&managed)?;
        if let Err(delete_err) = keystore.delete_secret(name) {
            managed.insert(name.to_string(), previous_profile);
            drop(self.write_managed_profiles(&managed));
            return Err(delete_err);
        }
        Ok(true)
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
        // Sanitize any plaintext credentials (for example, from an rsql.toml profile) before
        // persisting to profiles.toml.
        let (sanitized_url, _extracted) = extract_url_secret(&profile.url)?;
        profile.url = sanitized_url;
        try_inject_url_secret(&profile.url, secret)?;
        let mut managed = self.load_managed_profiles()?;
        let previous_secret = keystore.get_secret(name)?;
        keystore.set_secret(name, secret)?;
        profile.has_secret = true;
        managed.insert(name.to_string(), profile);
        if let Err(write_err) = self.write_managed_profiles(&managed) {
            rollback_keystore_secret(keystore, name, previous_secret.as_deref());
            return Err(write_err);
        }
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
        let mut managed = self.load_managed_profiles()?;
        let previous_profile = managed.get(name).cloned();
        profile.has_secret = false;
        if previous_profile.is_some() {
            managed.insert(name.to_string(), profile);
            self.write_managed_profiles(&managed)?;
        }
        if let Err(delete_err) = keystore.delete_secret(name) {
            if let Some(prev) = previous_profile {
                managed.insert(name.to_string(), prev);
                drop(self.write_managed_profiles(&managed));
            }
            return Err(delete_err);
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
        let needs_placeholder = has_secret_placeholder(&profile.url);
        if !needs_placeholder && !profile.has_secret {
            return Ok(profile.url.clone());
        }

        let secret = keystore.get_secret(name)?;
        match secret {
            Some(secret) => try_inject_url_secret(&profile.url, &secret),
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
        static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

        create_dir_all(&self.config_dir).map_err(|error| {
            Error::IoError(format!(
                "Failed to create configuration directory '{}': {error}",
                self.config_dir.display()
            ))
        })?;
        let path = self.profiles_file_path();
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if meta.file_type().is_symlink() {
                return Err(Error::IoError(format!(
                    "Failed to open '{}' for writing: refusing to follow symlink",
                    path.display()
                )));
            }
            if meta.file_type().is_dir() {
                return Err(Error::IoError(format!(
                    "Failed to open '{}' for writing: target is a directory",
                    path.display()
                )));
            }
        }

        let file_data = ProfilesFile {
            profiles: profiles.clone(),
        };
        let contents = serialize_profiles_toml(&file_data)?;

        let pid = std::process::id();
        let (temp_path, mut file) = loop {
            let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let candidate = self
                .config_dir
                .join(format!(".{PROFILES_FILE_NAME}.{pid}.{seq}.tmp"));
            let mut open_options = OpenOptions::new();
            open_options.write(true).create_new(true);
            #[cfg(unix)]
            set_restricted_permissions(&mut open_options);

            match open_options.open(&candidate) {
                Ok(file) => break (candidate, file),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => {
                    return Err(Error::IoError(format!(
                        "Failed to open '{}' for writing: {error}",
                        path.display()
                    )));
                }
            }
        };

        let write_result =
            write_profile_contents(&mut file, &path, contents.as_bytes()).and_then(|()| {
                file.sync_all().map_err(|error| {
                    Error::IoError(format!(
                        "Failed to sync profiles to '{}': {error}",
                        path.display()
                    ))
                })
            });
        drop(file);

        if let Err(error) = write_result {
            drop(std::fs::remove_file(&temp_path));
            return Err(error);
        }

        if let Err(error) = std::fs::rename(&temp_path, &path) {
            drop(std::fs::remove_file(&temp_path));
            return Err(Error::IoError(format!(
                "Failed to replace '{}': {error}",
                path.display()
            )));
        }

        crate::configuration::restrict_file_permissions(&path);
        Ok(())
    }
}

fn rollback_keystore_secret(keystore: &dyn SecretStore, name: &str, previous: Option<&str>) {
    match previous {
        Some(prev) => drop(keystore.set_secret(name, prev)),
        None => drop(keystore.delete_secret(name)),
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
    fn test_extract_and_inject_password_secret() -> Result<()> {
        let raw =
            "postgresql://readonly:p%40ss%3Aword@db.example.com:5432/analytics?sslmode=require";
        let (sanitized, secret) = extract_url_secret(raw)?;
        assert_eq!(
            sanitized,
            format!(
                "postgresql://readonly:{SECRET_PLACEHOLDER}@db.example.com:5432/analytics?sslmode=require"
            )
        );
        assert_eq!(secret.as_deref(), Some("p@ss:word"));

        let resolved = inject_url_secret(&sanitized, secret.as_deref().unwrap());
        assert_eq!(resolved, raw);
        Ok(())
    }

    #[test]
    fn test_extract_and_inject_query_token_secret() -> Result<()> {
        let url = "https://example.test/db?port=123&token=";
        assert_eq!(extract_url_secret(url)?, (url.to_string(), None));
        let raw = "clickhouse://db.example.com:8443/default?access_token=tok_123&scheme=https";
        let (sanitized, secret) = extract_url_secret(raw)?;
        assert_eq!(
            sanitized,
            format!(
                "clickhouse://db.example.com:8443/default?access_token={SECRET_PLACEHOLDER}&scheme=https"
            )
        );
        assert_eq!(secret.as_deref(), Some("tok_123"));

        let resolved = inject_url_secret(&sanitized, "tok_123");
        assert_eq!(resolved, raw);
        Ok(())
    }

    #[test]
    fn test_extract_rejects_multi_secret_and_placeholder_plus_plaintext() -> Result<()> {
        // Placeholder in password + plaintext sensitive query param must be rejected
        let placeholder_plus_query =
            format!("athena://ak:{SECRET_PLACEHOLDER}@host/db?session_token=PLAIN");
        assert!(extract_url_secret(&placeholder_plus_query).is_err());

        // Plaintext password + plaintext placeholder in query param must be rejected
        let pw_plus_placeholder =
            format!("athena://ak:PLAIN@host/db?session_token={SECRET_PLACEHOLDER}");
        assert!(extract_url_secret(&pw_plus_placeholder).is_err());

        // Distinct password and query secret must be rejected
        let pw_and_query = "athena://ak:secret_one@host/db?session_token=secret_two";
        assert!(extract_url_secret(pw_and_query).is_err());

        // Multiple distinct sensitive query params must be rejected
        let two_query_secrets = "https://example.com/data.csv?api_key=one&_headers=Auth=two";
        assert!(extract_url_secret(two_query_secrets).is_err());

        // Repeated identical secret is sanitized everywhere
        let repeated = "athena://ak:same_secret@host/db?session_token=same_secret";
        let (sanitized, secret) = extract_url_secret(repeated)?;
        assert_eq!(secret.as_deref(), Some("same_secret"));
        assert_eq!(
            sanitized,
            format!("athena://ak:{SECRET_PLACEHOLDER}@host/db?session_token={SECRET_PLACEHOLDER}")
        );
        assert!(!sanitized.contains("same_secret"));

        // ProfileStore::save rejects multi-secret URL without writing profiles.toml
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        let save_err = store.save(
            "bad_multi",
            Profile {
                url: placeholder_plus_query,
                ..Default::default()
            },
            None,
            &keystore,
        );
        assert!(save_err.is_err());
        assert!(!store.profiles_file_path().exists());
        Ok(())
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
    fn test_opaque_jdbc_h2_extract_inject_and_redact() -> Result<()> {
        // 1. Nested sub-URL userinfo (with percent-encoded special chars)
        let jdbc_pg = "jdbc:postgresql://user:p%40ss%3Aword@host:5432/db";
        let (sanitized, secret) = extract_url_secret(jdbc_pg)?;
        assert_eq!(
            sanitized,
            format!("jdbc:postgresql://user:{SECRET_PLACEHOLDER}@host:5432/db")
        );
        assert_eq!(secret.as_deref(), Some("p@ss:word"));
        assert_eq!(inject_url_secret(&sanitized, "p@ss:word"), jdbc_pg);
        assert_eq!(
            redact_url(jdbc_pg),
            "jdbc:postgresql://user:***@host:5432/db"
        );
        assert_eq!(redact_url(&sanitized), sanitized);

        // 2. Opaque URL with sensitive query param must preserve `jdbc:` (never `jdbc://`)
        let jdbc_query = "jdbc:postgresql://host:5432/db?password=secret";
        let (sanitized, secret) = extract_url_secret(jdbc_query)?;
        assert_eq!(
            sanitized,
            format!("jdbc:postgresql://host:5432/db?password={SECRET_PLACEHOLDER}")
        );
        assert_eq!(secret.as_deref(), Some("secret"));
        assert_eq!(inject_url_secret(&sanitized, "secret"), jdbc_query);
        assert_eq!(
            redact_url(jdbc_query),
            "jdbc:postgresql://host:5432/db?password=***"
        );

        // 3. Multi-secret rejection across nested userinfo and query param
        assert!(
            extract_url_secret("jdbc:postgresql://user:secret1@host:5432/db?password=secret2")
                .is_err()
        );
        assert!(
            extract_url_secret(&format!(
                "jdbc:postgresql://user:{SECRET_PLACEHOLDER}@host:5432/db?password=secret2"
            ))
            .is_err()
        );
        assert_eq!(
            redact_url("jdbc:postgresql://user:secret1@host:5432/db?password=secret2"),
            "jdbc:postgresql://user:***@host:5432/db?password=***"
        );

        // 4. Semicolon-delimited JDBC H2, H2, and SQL Server URLs (including raw special chars)
        for (raw, expected_sanitized, expected_secret, expected_redacted) in [
            (
                "jdbc:h2:mem:test;USER=sa;PASSWORD=secret",
                format!("jdbc:h2:mem:test;USER=sa;PASSWORD={SECRET_PLACEHOLDER}"),
                "secret",
                "jdbc:h2:mem:test;USER=sa;PASSWORD=***",
            ),
            (
                "jdbc:h2:mem:test;USER=sa;PASSWORD=p@ss:1!",
                format!("jdbc:h2:mem:test;USER=sa;PASSWORD={SECRET_PLACEHOLDER}"),
                "p@ss:1!",
                "jdbc:h2:mem:test;USER=sa;PASSWORD=***",
            ),
            (
                "h2:mem:test;USER=sa;PASSWORD=secret",
                format!("h2:mem:test;USER=sa;PASSWORD={SECRET_PLACEHOLDER}"),
                "secret",
                "h2:mem:test;USER=sa;PASSWORD=***",
            ),
            (
                "jdbc:sqlserver://host:1433;user=sa;password=secret",
                format!("jdbc:sqlserver://host:1433;user=sa;password={SECRET_PLACEHOLDER}"),
                "secret",
                "jdbc:sqlserver://host:1433;user=sa;password=***",
            ),
            (
                "h2://localhost/~/test;USER=sa;PASSWORD=p@ss:1",
                format!("h2://localhost/~/test;USER=sa;PASSWORD={SECRET_PLACEHOLDER}"),
                "p@ss:1",
                "h2://localhost/~/test;USER=sa;PASSWORD=***",
            ),
        ] {
            let (sanitized, secret) = extract_url_secret(raw)?;
            assert_eq!(sanitized, expected_sanitized, "{raw}");
            assert_eq!(secret.as_deref(), Some(expected_secret), "{raw}");
            assert_eq!(inject_url_secret(&sanitized, expected_secret), raw, "{raw}");
            assert_eq!(redact_url(raw), expected_redacted, "{raw}");
            assert_eq!(redact_url(&sanitized), sanitized, "{raw}");
            // Re-extracting an already sanitized URL is a no-op
            assert_eq!(extract_url_secret(&sanitized)?, (sanitized, None));
        }

        // 5. Multi-secret semicolon URL rejected
        assert!(extract_url_secret("jdbc:h2:mem:test;PASSWORD=one;TOKEN=two").is_err());

        // 6. Inject without placeholder into nested JDBC URL with host
        assert_eq!(
            inject_url_secret("jdbc:postgresql://user@host:5432/db", "my-secret"),
            "jdbc:postgresql://user:my-secret@host:5432/db"
        );
        Ok(())
    }

    #[test]
    fn test_unparseable_and_profile_store_opaque_urls() -> Result<()> {
        // Unparseable URLs with credential delimiters must be redacted & rejected by extract
        for unparseable in [
            "postgresql://user:pa#ss@host/db",
            "jdbc:postgresql://user:pa#ss@host/db",
            "postgresql://user:secret@bad host/db",
            "jdbc:postgresql://user:secret@bad host/db",
            "not a url with user:pw@host",
            "h2://mem:test;USER=sa;PASSWORD=secret",
        ] {
            assert_eq!(redact_url(unparseable), "<redacted-url>", "{unparseable}");
            assert!(extract_url_secret(unparseable).is_err(), "{unparseable}");
        }

        // 8. Space in password never leaks verbatim in redact_url or extract_url_secret
        for spaced in [
            "postgresql://user:pa ss@host/db",
            "jdbc:postgresql://user:pa ss@host/db",
        ] {
            let redacted = redact_url(spaced);
            assert!(!redacted.contains("pa ss"), "{spaced} -> {redacted}");
            assert!(!redacted.contains("pa%20ss"), "{spaced} -> {redacted}");
            if let Ok((sanitized, secret)) = extract_url_secret(spaced) {
                assert!(!sanitized.contains("pa ss"));
                assert!(!sanitized.contains("pa%20ss"));
                assert_eq!(secret.as_deref(), Some("pa ss"));
            }
        }

        // 9. ProfileStore::save stores JDBC/H2 secret in keystore and never writes plaintext to TOML
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        let saved = store.save(
            "h2_profile",
            Profile {
                url: "jdbc:h2:mem:test;USER=sa;PASSWORD=supersecret".to_string(),
                ..Default::default()
            },
            None,
            &keystore,
        )?;
        assert!(saved.has_secret);
        assert_eq!(
            saved.url,
            format!("jdbc:h2:mem:test;USER=sa;PASSWORD={SECRET_PLACEHOLDER}")
        );
        let raw_toml = read_to_string(store.profiles_file_path())?;
        assert!(!raw_toml.contains("supersecret"));
        let resolved = store.resolve_url("h2_profile", &saved, &keystore)?;
        assert_eq!(resolved, "jdbc:h2:mem:test;USER=sa;PASSWORD=supersecret");

        // Unparseable credential URL is rejected by ProfileStore::save without writing profiles.toml
        let dir2 = TempDir::new()?;
        let store2 = ProfileStore::new(dir2.path(), "rsql");
        assert!(
            store2
                .save(
                    "bad_url",
                    Profile {
                        url: "postgresql://user:pa#ss@host/db".to_string(),
                        ..Default::default()
                    },
                    None,
                    &keystore,
                )
                .is_err()
        );
        assert!(!store2.profiles_file_path().exists());
        Ok(())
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
            extract_url_secret(&placeholder).unwrap(),
            (placeholder.clone(), None)
        );
        assert_eq!(
            extract_url_secret("not-a-url").unwrap(),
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

        // Malformed-authority credential smuggling and fragment-split secrets fail closed
        for ambiguous in [
            "postgres://user:1234?secret@host/db",
            "postgres://user:1234/secret@host/db",
            "postgres://user:?secret@host/db",
            "jdbc:postgres://user:1234?secret@host/db",
            "postgresql://host/db?password=pa#ss",
            "postgresql://host/db?password=#ss",
            "h2:mem:test;PASSWORD=pa#ss",
            "jdbc:h2:mem:test;USER=sa;PASSWORD=pa#ss",
        ] {
            assert_eq!(redact_url(ambiguous), "<redacted-url>", "{ambiguous}");
            assert!(
                extract_url_secret(ambiguous).is_err(),
                "expected extract_url_secret to reject ambiguous URL: {ambiguous}"
            );
        }

        // Expanded sensitive query keys are extracted and redacted
        for key in [
            "x-api-key",
            "api-key",
            "bearer",
            "jwt",
            "credential",
            "access_key",
            "sig",
            "signature",
        ] {
            let url = format!("https://example.com/data.csv?{key}=mysecret&other=1");
            assert_eq!(
                redact_url(&url),
                format!("https://example.com/data.csv?{key}=***&other=1"),
                "redact key {key}"
            );
            let (sanitized, secret) = extract_url_secret(&url).unwrap();
            assert_eq!(
                sanitized,
                format!("https://example.com/data.csv?{key}={SECRET_PLACEHOLDER}&other=1"),
                "extract key {key}"
            );
            assert_eq!(secret.as_deref(), Some("mysecret"), "secret key {key}");
        }

        // Legitimate URLs with email addresses in query params are unaffected
        let email_url = "https://example.com:8443/users?email=a@b.com";
        assert_eq!(redact_url(email_url), email_url);
        assert_eq!(
            extract_url_secret(email_url).unwrap(),
            (email_url.to_string(), None)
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

    #[test]
    fn test_percent_encoded_placeholder_and_semicolon_spaces_and_store_safety() -> Result<()> {
        // Percent-encoded ${secret} placeholder must not bypass multi-secret check or mis-inject
        assert!(
            extract_url_secret("athena://ak:$%7Bsecret%7D@host/db?session_token=PLAIN").is_err()
        );
        let encoded_query = "clickhouse://host/db?access_token=%24%7Bsecret%7D";
        assert_eq!(
            inject_url_secret(encoded_query, "tok123"),
            "clickhouse://host/db?access_token=tok123"
        );
        let encoded_pw = "postgresql://u:$%7Bsecret%7D@host/db";
        assert_eq!(
            inject_url_secret(encoded_pw, "p@ss"),
            "postgresql://u:p%40ss@host/db"
        );

        // Opaque JDBC/H2 URLs with spaces and braces in password round-trip cleanly
        let h2_spaces = "jdbc:h2:mem:test;USER=sa;PASSWORD=my pass{1}";
        let (sanitized, secret) = extract_url_secret(h2_spaces)?;
        assert_eq!(secret.as_deref(), Some("my pass{1}"));
        assert_eq!(inject_url_secret(&sanitized, "my pass{1}"), h2_spaces);

        // Ambiguous opaque semicolon password must fail closed
        for leaky in [
            "jdbc:postgresql://user:1234;secret@host:5432/db",
            "jdbc:postgresql://user:;secret@host:5432/db",
            "postgres://user:1234?a=pw@host",
        ] {
            assert_eq!(redact_url(leaky), "<redacted-url>", "{leaky}");
            assert!(extract_url_secret(leaky).is_err(), "{leaky}");
        }

        // remove() must NOT delete keystore secret for a profile only defined in rsql.toml
        let dir = TempDir::new()?;
        std::fs::write(
            dir.path().join("rsql.toml"),
            r#"
[profiles.from_main]
url = "postgresql://user:plaintextpw@host/db"
"#,
        )?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        keystore.set_secret("from_main", "existing_secret")?;
        assert!(!store.remove("from_main", &keystore)?);
        assert_eq!(
            keystore.get_secret("from_main")?.as_deref(),
            Some("existing_secret")
        );

        // set_secret() on an rsql.toml profile must sanitize plaintext password before writing profiles.toml
        store.set_secret("from_main", "new_secret", &keystore)?;
        let raw_profiles = read_to_string(store.profiles_file_path())?;
        assert!(!raw_profiles.contains("plaintextpw"));
        assert!(raw_profiles.contains(SECRET_PLACEHOLDER));

        // resolve_url handles percent-encoded placeholder even when has_secret is false
        let p = Profile {
            url: encoded_query.to_string(),
            has_secret: false,
            ..Default::default()
        };
        keystore.set_secret("enc", "tok999")?;
        assert_eq!(
            store.resolve_url("enc", &p, &keystore)?,
            "clickhouse://host/db?access_token=tok999"
        );

        // Profile Debug redacts embedded URL credentials
        let debug_str = format!(
            "{:?}",
            Profile {
                url: "postgresql://alice:TopSecret@db.example/app".to_string(),
                ..Default::default()
            }
        );
        assert!(!debug_str.contains("TopSecret"));

        // url_preserves_secret_target detects authority/scheme changes
        assert!(url_preserves_secret_target(
            "postgresql://alice@host.a:5432/db1",
            "postgresql://alice@host.a:5432/db2"
        ));
        assert!(!url_preserves_secret_target(
            "postgresql://alice@host.a:5432/db1",
            "postgresql://alice@evil.b:5432/db1"
        ));
        assert!(!url_preserves_secret_target(
            "postgresql://alice@host.a:5432/db1",
            "postgresql://bob@host.a:5432/db1"
        ));

        // try_inject_url_secret rejects property injection / truncation delimiters in JDBC/H2
        let h2_placeholder = format!("jdbc:h2:mem:test;USER=sa;PASSWORD={SECRET_PLACEHOLDER}");
        for bad_secret in ["pw;INIT=RUNSCRIPT", "pw#frag", "pw?q=1", "pw\nnext"] {
            assert!(
                try_inject_url_secret(&h2_placeholder, bad_secret).is_err(),
                "{bad_secret:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_semicolon_query_percent_encoded_keys_and_oracle_opaque_urls() -> Result<()> {
        for url in [
            "jdbc:postgresql://host:5432/db?user=alice;password=MySecret",
            "sqlserver://host/db?user=sa;password=MySecret",
            "jdbc:h2:mem:test;%70assword=MySecret",
            "https://host/data?%20bearer=MySecret",
            "https://host/data?+auth=MySecret",
            "https://host/data?%20pwd=MySecret",
            "https://host/data?%20cookie=MySecret",
        ] {
            let redacted = redact_url(url);
            assert!(
                !redacted.contains("MySecret"),
                "redact leaked: {url} -> {redacted}"
            );
            let (sanitized, secret) = extract_url_secret(url)?;
            assert!(
                !sanitized.contains("MySecret"),
                "extract leaked: {url} -> {sanitized}"
            );
            assert_eq!(secret.as_deref(), Some("MySecret"), "extract secret: {url}");
        }
        for oracle_url in [
            "jdbc:oracle:thin:scott/tiger@myhost/orcl",
            "jdbc:oracle:thin:scott/tiger@//myhost/orcl",
        ] {
            assert_eq!(redact_url(oracle_url), "<redacted-url>", "{oracle_url}");
            assert!(extract_url_secret(oracle_url).is_err(), "{oracle_url}");
        }
        Ok(())
    }

    #[test]
    fn test_host_semicolon_single_slash_and_backslash_regressions() -> Result<()> {
        // 1. Non-special hierarchical URLs with semicolon properties in host_str()
        for (raw, expected_sanitized, expected_secret, expected_redacted) in [
            (
                "h2://mydb;USER=sa;PASSWORD=supersecret",
                format!("h2://mydb;USER=sa;PASSWORD={SECRET_PLACEHOLDER}"),
                "supersecret",
                "h2://mydb;USER=sa;PASSWORD=***",
            ),
            (
                "h2://localhost;USER=sa;PASSWORD=supersecret/db",
                format!("h2://localhost;USER=sa;PASSWORD={SECRET_PLACEHOLDER}/db"),
                "supersecret",
                "h2://localhost;USER=sa;PASSWORD=***/db",
            ),
            (
                "sqlserver://myserver;user=sa;password=supersecret",
                format!("sqlserver://myserver;user=sa;password={SECRET_PLACEHOLDER}"),
                "supersecret",
                "sqlserver://myserver;user=sa;password=***",
            ),
        ] {
            let (sanitized, secret) = extract_url_secret(raw)?;
            assert_eq!(sanitized, expected_sanitized, "{raw}");
            assert_eq!(secret.as_deref(), Some(expected_secret), "{raw}");
            assert_eq!(try_inject_url_secret(&sanitized, expected_secret)?, raw);
            assert_eq!(inject_url_secret(&sanitized, expected_secret), raw);
            assert_eq!(redact_url(raw), expected_redacted, "{raw}");
            assert_eq!(redact_url(&sanitized), sanitized, "{raw}");
            assert_eq!(extract_url_secret(&sanitized)?, (sanitized, None));
        }

        // Strict injection rejects delimiter/authority smuggling in host semicolon properties
        let host_placeholder =
            format!("sqlserver://myserver;user=sa;password={SECRET_PLACEHOLDER}");
        for bad in ["pw;encrypt=false", "p@ss", "a/b", "a:1433", "pw#frag"] {
            assert!(
                try_inject_url_secret(&host_placeholder, bad).is_err(),
                "{bad}"
            );
        }

        // 2. Single-slash hierarchical URLs (`h2:/...`) preserve single-colon prefix and full path
        for (raw, expected_sanitized, expected_secret, expected_redacted) in [
            (
                "h2:/test;USER=sa;PASSWORD=supersecret",
                format!("h2:/test;USER=sa;PASSWORD={SECRET_PLACEHOLDER}"),
                "supersecret",
                "h2:/test;USER=sa;PASSWORD=***",
            ),
            (
                "h2:/tmp/test;USER=sa;PASSWORD=supersecret",
                format!("h2:/tmp/test;USER=sa;PASSWORD={SECRET_PLACEHOLDER}"),
                "supersecret",
                "h2:/tmp/test;USER=sa;PASSWORD=***",
            ),
            (
                "h2:/é/test;USER=sa;PASSWORD=supersecret",
                format!("h2:/é/test;USER=sa;PASSWORD={SECRET_PLACEHOLDER}"),
                "supersecret",
                "h2:/é/test;USER=sa;PASSWORD=***",
            ),
        ] {
            let (sanitized, secret) = extract_url_secret(raw)?;
            assert_eq!(sanitized, expected_sanitized, "{raw}");
            assert_eq!(secret.as_deref(), Some(expected_secret), "{raw}");
            assert_eq!(try_inject_url_secret(&sanitized, expected_secret)?, raw);
            assert_eq!(inject_url_secret(&sanitized, expected_secret), raw);
            assert_eq!(redact_url(raw), expected_redacted, "{raw}");
            assert_eq!(redact_url(&sanitized), sanitized, "{raw}");
            assert_eq!(extract_url_secret(&sanitized)?, (sanitized, None));
        }

        // 3. Ambiguous username/host semicolon, backslash password, and control-char URLs fail closed
        for leaky in [
            "h2://mydb;USER=sa;PASSWORD=p@ss",
            "sqlserver://host;user=sa;password=pa#ss",
            "h2://PASSWORD=supersecret;USER=sa",
            "h2://mydb;USER=sa;PASSWORD=p:1234",
            r"https://user:\MySecret@host/data.csv",
            r"https://user:1234\MySecret@host/data.csv",
            r"https:\\user:\MySecret@host/data.csv",
            "https:\t//user:1234/MySecret@host/data.csv",
            "https:/\n/user:secret@host/data.csv",
        ] {
            assert_eq!(redact_url(leaky), "<redacted-url>", "{leaky}");
            assert!(extract_url_secret(leaky).is_err(), "{leaky}");
        }
        Ok(())
    }

    #[test]
    fn test_special_scheme_backslash_and_single_colon_regressions() -> Result<()> {
        for leaky in [
            r"https://host\dir;password=MYSECRET",
            "https:host/dir;password=MYSECRET",
            r"https:\\host/dir;password=MYSECRET",
            "https:///host/dir;password=MYSECRET",
            r"file://host\dir;password=MYSECRET",
            r"file:///C:\dir;password=MYSECRET",
        ] {
            let redacted = redact_url(leaky);
            assert_eq!(redacted, "<redacted-url>", "{leaky}");
            assert!(!redacted.contains("MYSECRET"), "{leaky}");
            assert!(extract_url_secret(leaky).is_err(), "{leaky}");
        }

        // Canonical special-scheme path semicolon property extracts and redacts without duplication
        let canonical_https = "https://host/dir;password=MYSECRET";
        let (sanitized, secret) = extract_url_secret(canonical_https)?;
        assert_eq!(
            sanitized,
            format!("https://host/dir;password={SECRET_PLACEHOLDER}")
        );
        assert_eq!(secret.as_deref(), Some("MYSECRET"));
        assert_eq!(redact_url(canonical_https), "https://host/dir;password=***");
        assert_eq!(
            try_inject_url_secret(&sanitized, "MYSECRET")?,
            canonical_https
        );

        // Low-level hierarchical splitter handles WHATWG special schemes faithfully
        for (raw, expected_auth, expected_path) in [
            (
                r"https://host\dir;password=MYSECRET",
                Some("host"),
                r"\dir;password=MYSECRET",
            ),
            (
                "https:host/dir;password=MYSECRET",
                Some("host"),
                "/dir;password=MYSECRET",
            ),
            (
                r"https:\\host/dir;password=MYSECRET",
                Some("host"),
                "/dir;password=MYSECRET",
            ),
            (
                "https:///host/dir;password=MYSECRET",
                Some("host"),
                "/dir;password=MYSECRET",
            ),
            (
                r"file://host\dir;password=MYSECRET",
                Some("host"),
                r"\dir;password=MYSECRET",
            ),
            (
                r"file://C:\dir;password=MYSECRET",
                None,
                r"C:\dir;password=MYSECRET",
            ),
        ] {
            let parsed = Url::parse(raw).map_err(|err| Error::Configuration(err.to_string()))?;
            assert_eq!(
                raw_hierarchical_authority_and_path(raw, &parsed),
                (expected_auth, expected_path),
                "{raw}"
            );
        }

        // inject_hierarchical_placeholder does not misclassify special-scheme backslash paths as
        // hosts, while try_inject_url_secret fails closed on ambiguous special-scheme URLs.
        for (template, expected) in [
            (
                format!(r"https://host\dir;password={SECRET_PLACEHOLDER}"),
                r"https://host\dir;password=p@ss:1",
            ),
            (
                format!("https:host/dir;password={SECRET_PLACEHOLDER}"),
                "https:host/dir;password=p@ss:1",
            ),
        ] {
            assert!(
                try_inject_url_secret(&template, "p@ss:1").is_err(),
                "try_inject_url_secret must reject ambiguous URL: {template}"
            );
            let parsed =
                Url::parse(&template).map_err(|err| Error::Configuration(err.to_string()))?;
            let encoded = utf8_percent_encode("p@ss:1", CREDENTIAL_ENCODE_SET).to_string();
            assert_eq!(
                inject_hierarchical_placeholder(&template, &parsed, "p@ss:1", &encoded, true)?,
                expected,
                "{template}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_fully_percent_encoded_placeholder_variants() -> Result<()> {
        // Multi-secret / placeholder+plaintext checks catch encoded characters inside "secret"
        for encoded_ph in [
            "%24%7B%73ecret%7D",
            "${%73ecret}",
            "%24%7b%73%65%63%72%65%74%7d",
        ] {
            let pw_ph_plus_query = format!("athena://ak:{encoded_ph}@host/db?session_token=PLAIN");
            assert!(
                extract_url_secret(&pw_ph_plus_query).is_err(),
                "{pw_ph_plus_query}"
            );
            let pw_plain_plus_query_ph =
                format!("athena://ak:PLAIN@host/db?session_token={encoded_ph}");
            assert!(
                extract_url_secret(&pw_plain_plus_query_ph).is_err(),
                "{pw_plain_plus_query_ph}"
            );

            let query_url = format!("https://user@host/db?token={encoded_ph}");
            assert!(has_secret_placeholder(&query_url), "{query_url}");
            assert_eq!(
                inject_url_secret(&query_url, "my-tok"),
                "https://user@host/db?token=my-tok",
                "{query_url}"
            );
            assert_eq!(
                try_inject_url_secret(&query_url, "my-tok")?,
                "https://user@host/db?token=my-tok",
                "{query_url}"
            );

            // ProfileStore::resolve_url returns MissingSecret when keystore has no secret
            let dir = TempDir::new()?;
            let store = ProfileStore::new(dir.path(), "rsql");
            let keystore = MemoryKeystore::new();
            let profile = Profile {
                url: query_url.clone(),
                has_secret: false,
                ..Default::default()
            };
            let err = store
                .resolve_url("enc_profile", &profile, &keystore)
                .expect_err("expected MissingSecret");
            assert!(
                matches!(err, Error::MissingSecret(_)),
                "expected Error::MissingSecret for {query_url}, got {err:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_url_preserves_secret_target_blocks_query_and_semicolon_overrides() {
        assert!(url_preserves_secret_target(
            "postgresql://alice@db.internal:5432/db1?sslmode=require&connect_timeout=5",
            "postgresql://alice@db.internal:5432/db2?connect_timeout=5&sslmode=require"
        ));
        for (prev, next) in [
            (
                "postgresql://alice@db.internal:5432/prod",
                "postgresql://alice@db.internal:5432/prod?host=attacker.example&sslmode=disable",
            ),
            (
                "postgresql://alice@db.internal:5432/prod?sslmode=verify-full",
                "postgresql://alice@db.internal:5432/prod?sslmode=disable",
            ),
            (
                "postgresql://alice@db.internal:5432/prod",
                "postgresql://alice@db.internal:5432/prod?sslkey=/tmp/evil.key",
            ),
            (
                "sqlserver://sa@db.internal:1433/prod",
                "sqlserver://sa@db.internal:1433/prod?server=attacker.example:1433&encrypt=false",
            ),
            (
                "sqlserver://sa@db.internal:1433/prod",
                "sqlserver://sa@db.internal:1433/prod;server=attacker.example:1433;encrypt=false",
            ),
            (
                "sqlserver://myserver;user=sa;password=${secret}",
                "sqlserver://myserver;user=sa;encrypt=false;password=${secret}",
            ),
            (
                "s3://mybucket/data.parquet",
                "s3://mybucket/data.parquet?scheme=http",
            ),
            (
                "athena://us-east-1/analytics?scheme=https",
                "athena://us-east-1/analytics?scheme=http",
            ),
            (
                "postgresql://alice@db.internal:5432/prod?sslmode=require&sslmode=disable",
                "postgresql://alice@db.internal:5432/prod?sslmode=disable&sslmode=require",
            ),
        ] {
            assert!(
                !url_preserves_secret_target(prev, next),
                "expected secret target change to be rejected: {prev} -> {next}"
            );
        }
    }

    #[test]
    fn test_placeholder_rejected_in_non_credential_slots() -> Result<()> {
        let base_pw_url = format!("postgresql://user:{SECRET_PLACEHOLDER}@db:5432/app");
        let implicit_pw_url = "postgresql://user@db:5432/app";

        // Same credential slot (explicit password <-> implicit password) is preserved
        assert!(url_preserves_secret_target(
            &base_pw_url,
            "postgresql://user@db:5432/other_db"
        ));
        assert!(url_preserves_secret_target(
            implicit_pw_url,
            &format!("postgresql://user:{SECRET_PLACEHOLDER}@db:5432/other_db")
        ));

        // Non-credential placeholder positions must be rejected across injection, extraction,
        // and secret-target preservation
        for invalid_url in [
            format!("postgresql://user@db:5432/{SECRET_PLACEHOLDER}"),
            format!("postgresql://user@db:5432/app/{SECRET_PLACEHOLDER}"),
            "postgresql://user@db:5432/$%7Bsecret%7D".to_string(),
            format!("postgresql://user@db:5432/app#{SECRET_PLACEHOLDER}"),
            "postgresql://user@db:5432/app#%24%7Bsecret%7D".to_string(),
            format!("postgresql://{SECRET_PLACEHOLDER}@db:5432/app"),
            "postgresql://%24%7Bsecret%7D@db:5432/app".to_string(),
            format!("postgresql://{SECRET_PLACEHOLDER}:pw@db:5432/app"),
            format!("postgresql://user@{SECRET_PLACEHOLDER}:5432/app"),
            "postgresql://user@%24%7Bsecret%7D:5432/app".to_string(),
            format!("postgresql://user@{SECRET_PLACEHOLDER}.evil.example:5432/app"),
            format!("postgresql://user@db:5432/app?application_name={SECRET_PLACEHOLDER}"),
            "postgresql://user@db:5432/app?application_name=%24%7Bsecret%7D".to_string(),
            format!("postgresql://user@db:5432/app?{SECRET_PLACEHOLDER}=1"),
            format!("postgresql://user@db:5432/app?user=x;application_name={SECRET_PLACEHOLDER}"),
            format!("postgresql://user:{SECRET_PLACEHOLDER}@db:5432/{SECRET_PLACEHOLDER}"),
            format!("jdbc:postgresql://user@db:5432/{SECRET_PLACEHOLDER}"),
            format!("jdbc:h2:mem:{SECRET_PLACEHOLDER}"),
            format!("jdbc:h2:mem:test;USER={SECRET_PLACEHOLDER}"),
            format!("h2://mydb;USER={SECRET_PLACEHOLDER}"),
            format!("h2:/test;USER={SECRET_PLACEHOLDER}"),
        ] {
            assert!(
                try_inject_url_secret(&invalid_url, "SuperSecret123").is_err(),
                "try_inject_url_secret must reject non-credential placeholder: {invalid_url}"
            );
            let non_strict = inject_url_secret(&invalid_url, "SuperSecret123");
            assert!(
                !non_strict.contains("SuperSecret123"),
                "inject_url_secret must not leak secret into non-credential slot: {invalid_url} -> {non_strict}"
            );
            assert!(
                extract_url_secret(&invalid_url).is_err(),
                "extract_url_secret must reject non-credential placeholder: {invalid_url}"
            );
            assert!(
                !url_preserves_secret_target(&base_pw_url, &invalid_url),
                "url_preserves_secret_target must reject non-credential placeholder: {invalid_url}"
            );
            assert!(
                !url_preserves_secret_target(implicit_pw_url, &invalid_url),
                "url_preserves_secret_target (implicit) must reject non-credential placeholder: {invalid_url}"
            );
        }

        // Moving secret to a different credential slot is also rejected by url_preserves_secret_target
        assert!(!url_preserves_secret_target(
            &base_pw_url,
            &format!("postgresql://user@db:5432/app?password={SECRET_PLACEHOLDER}")
        ));
        assert!(!url_preserves_secret_target(
            &format!("clickhouse://db:8443/default?access_token={SECRET_PLACEHOLDER}"),
            &format!("clickhouse://db:8443/default?password={SECRET_PLACEHOLDER}")
        ));

        // Legitimate credential slots continue to inject cleanly
        assert_eq!(
            try_inject_url_secret(&base_pw_url, "s3cr3t")?,
            "postgresql://user:s3cr3t@db:5432/app"
        );
        assert_eq!(
            try_inject_url_secret(
                &format!("jdbc:postgresql://host:5432/db?user=alice;password={SECRET_PLACEHOLDER}"),
                "s3cr3t"
            )?,
            "jdbc:postgresql://host:5432/db?user=alice;password=s3cr3t"
        );
        Ok(())
    }

    #[test]
    fn test_dotted_property_keys_and_semicolon_queries() -> Result<()> {
        // Dotted semicolon property keys extract, inject, validate, and redact cleanly
        let dotted_raw = "jdbc:h2:mem:test;ssl.keystore.password=TopSecret123";
        let dotted_sanitized =
            format!("jdbc:h2:mem:test;ssl.keystore.password={SECRET_PLACEHOLDER}");
        let (sanitized, secret) = extract_url_secret(dotted_raw)?;
        assert_eq!(sanitized, dotted_sanitized);
        assert_eq!(secret.as_deref(), Some("TopSecret123"));
        assert_eq!(
            try_inject_url_secret(&dotted_sanitized, "TopSecret123")?,
            dotted_raw
        );
        assert_eq!(
            extract_url_secret(&dotted_sanitized)?,
            (dotted_sanitized.clone(), None)
        );
        assert_eq!(
            redact_url(dotted_raw),
            "jdbc:h2:mem:test;ssl.keystore.password=***"
        );
        assert_eq!(redact_url(&dotted_sanitized), dotted_sanitized);
        assert_eq!(
            redact_url("https://host/data#ssl.password=TopSecret123"),
            "<redacted-url>"
        );
        assert!(extract_url_secret("https://host/data#ssl.password=TopSecret123").is_err());
        assert!(!is_property_key("."));
        assert!(!is_property_key(".."));

        // Sensitive leading query keys are NOT split on `;` because RFC 3986 / `Url::query_pairs()`
        // splits query parameters only on `&` (so `;...` is part of the secret value).
        let sqlserver_semi_pw = "sqlserver://host:1433/db?password=MySecret;encrypt=true";
        let (sanitized_sqlserver, secret_sqlserver) = extract_url_secret(sqlserver_semi_pw)?;
        assert_eq!(
            sanitized_sqlserver,
            format!("sqlserver://host:1433/db?password={SECRET_PLACEHOLDER}")
        );
        assert_eq!(secret_sqlserver.as_deref(), Some("MySecret;encrypt=true"));
        assert_eq!(
            redact_url(sqlserver_semi_pw),
            "sqlserver://host:1433/db?password=***"
        );

        // Non-sensitive leading query keys still split semicolon tails & detect multiple secrets
        let non_sensitive_leading = "jdbc:postgresql://host:5432/db?a=1;password=secret";
        let (sanitized_ns, secret_ns) = extract_url_secret(non_sensitive_leading)?;
        assert_eq!(
            sanitized_ns,
            format!("jdbc:postgresql://host:5432/db?a=1;password={SECRET_PLACEHOLDER}")
        );
        assert_eq!(secret_ns.as_deref(), Some("secret"));
        assert_eq!(
            try_inject_url_secret(&sanitized_ns, "secret")?,
            non_sensitive_leading
        );
        assert_eq!(
            redact_url(non_sensitive_leading),
            "jdbc:postgresql://host:5432/db?a=1;password=***"
        );
        assert!(
            extract_url_secret("jdbc:postgresql://host:5432/db?a=1;password=Secret1;token=Secret2")
                .is_err()
        );
        assert_eq!(
            redact_url("jdbc:postgresql://host:5432/db?a=1;password=Secret1;token=Secret2"),
            "jdbc:postgresql://host:5432/db?a=1;password=***;token=***"
        );

        // Single raw password containing literal ';' without trailing property stays intact
        let literal_semi = "https://host/data?password=my;pass";
        let (sanitized_semi, secret_semi) = extract_url_secret(literal_semi)?;
        assert_eq!(
            sanitized_semi,
            format!("https://host/data?password={SECRET_PLACEHOLDER}")
        );
        assert_eq!(secret_semi.as_deref(), Some("my;pass"));
        assert_eq!(redact_url(literal_semi), "https://host/data?password=***");
        Ok(())
    }

    #[test]
    fn test_sensitive_leading_query_key_semicolon_values() -> Result<()> {
        for (raw, expected_sanitized, expected_secret, expected_redacted) in [
            (
                "postgresql://host:5432/db?password=my;k=secretpart",
                format!("postgresql://host:5432/db?password={SECRET_PLACEHOLDER}"),
                "my;k=secretpart",
                "postgresql://host:5432/db?password=***",
            ),
            (
                "https://example.com/data.csv?cookie=sid=SECRET1;csrf=SECRET2",
                format!("https://example.com/data.csv?cookie={SECRET_PLACEHOLDER}"),
                "sid=SECRET1;csrf=SECRET2",
                "https://example.com/data.csv?cookie=***",
            ),
            (
                "https://example.com/data.csv?_headers=Cookie=sid=SECRET1;csrf=SECRET2",
                format!("https://example.com/data.csv?_headers={SECRET_PLACEHOLDER}"),
                "Cookie=sid=SECRET1;csrf=SECRET2",
                "https://example.com/data.csv?_headers=***",
            ),
            (
                "https://example.com/data.csv?_headers=Authorization=Bearer%20tok;Proxy-Authorization=Basic%20SECRET",
                format!("https://example.com/data.csv?_headers={SECRET_PLACEHOLDER}"),
                "Authorization=Bearer tok;Proxy-Authorization=Basic SECRET",
                "https://example.com/data.csv?_headers=***",
            ),
            (
                "https://example.com/data.csv?Proxy-Authorization=Basic%20SECRET",
                format!("https://example.com/data.csv?Proxy-Authorization={SECRET_PLACEHOLDER}"),
                "Basic SECRET",
                "https://example.com/data.csv?Proxy-Authorization=***",
            ),
            (
                "https://example.com/data.csv?proxy_authorization=Basic%20SECRET",
                format!("https://example.com/data.csv?proxy_authorization={SECRET_PLACEHOLDER}"),
                "Basic SECRET",
                "https://example.com/data.csv?proxy_authorization=***",
            ),
            (
                "https://example.com/data.csv?_headers=Authorization=Bearer%20s1;X-Api-Key=k2",
                format!("https://example.com/data.csv?_headers={SECRET_PLACEHOLDER}"),
                "Authorization=Bearer s1;X-Api-Key=k2",
                "https://example.com/data.csv?_headers=***",
            ),
        ] {
            let (sanitized, secret) = extract_url_secret(raw)?;
            assert_eq!(sanitized, expected_sanitized, "{raw}");
            assert_eq!(secret.as_deref(), Some(expected_secret), "{raw}");
            assert_eq!(redact_url(raw), expected_redacted, "{raw}");
            assert_eq!(redact_url(&sanitized), sanitized, "{raw}");
            let injected = try_inject_url_secret(&sanitized, expected_secret)?;
            let parsed_injected =
                Url::parse(&injected).map_err(|err| Error::Configuration(err.to_string()))?;
            let (_, decoded_val) = parsed_injected
                .query_pairs()
                .next()
                .ok_or_else(|| Error::Configuration("missing query pair".to_string()))?;
            assert_eq!(decoded_val.as_ref(), expected_secret, "{raw}");
        }
        Ok(())
    }

    #[test]
    fn test_extract_rejects_multi_prefix_opaque_and_at_authority_smuggling() -> Result<()> {
        for leaky in [
            "jdbc:h2:tcp://user:;MySecret@host:9092/db",
            "jdbc:h2:tcp://user:1234;MySecret@host:9092/db",
            "jdbc:h2:tcp://user:?MySecret@host:9092/db",
            "jdbc:h2:tcp://user:1234?MySecret@host:9092/db",
            "jdbc:h2:tcp://user:1234/MySecret@host:9092/db",
            "postgres://alice@corp:/MySecret@db/app",
            "postgres://alice@corp:?MySecret@db/app",
            "postgres://alice@corp:1234/MySecret@db/app",
            "postgres://alice:foo@bar:1234/MySecret@db/app",
            "postgres://alice:foo@bar:1234?MySecret@db/app",
            "jdbc:postgresql://alice@corp:;MySecret@db/app",
            "postgres://alice:foo@bar/MySecret@db/app",
            "postgres://alice:foo@bar?MySecret@db/app",
            "jdbc:postgresql://alice:foo@bar;MySecret@db/app",
        ] {
            assert_eq!(redact_url(leaky), "<redacted-url>", "{leaky}");
            assert!(
                extract_url_secret(leaky).is_err(),
                "expected extract_url_secret to reject smuggled-authority URL: {leaky}"
            );
        }

        // Legitimate URL with credentials, port, and email query parameter still works cleanly
        let legit = "postgresql://user:pass@host:5432/db?email=a@b.com";
        let (sanitized, secret) = extract_url_secret(legit)?;
        assert_eq!(
            sanitized,
            format!("postgresql://user:{SECRET_PLACEHOLDER}@host:5432/db?email=a@b.com")
        );
        assert_eq!(secret.as_deref(), Some("pass"));
        assert_eq!(
            redact_url(legit),
            "postgresql://user:***@host:5432/db?email=a@b.com"
        );
        Ok(())
    }

    #[test]
    fn test_url_preserves_secret_target_rejects_amp_to_semicolon_substitution() {
        let prev = format!(
            "postgresql://alice:{SECRET_PLACEHOLDER}@db.internal:5432/prod?sslmode=verify-full&application_name=myapp"
        );
        let next = format!(
            "postgresql://alice:{SECRET_PLACEHOLDER}@db.internal:5432/prod?application_name=myapp;sslmode=verify-full"
        );
        assert!(!url_preserves_secret_target(&prev, &next));
        assert!(!url_preserves_secret_target(&next, &prev));
        assert!(!url_preserves_secret_target(
            &prev,
            &format!(
                "postgresql://alice:{SECRET_PLACEHOLDER}@db.internal:5432/prod?sslmode=verify-full;application_name=myapp"
            )
        ));
        assert!(!url_preserves_secret_target(
            &format!(
                "jdbc:postgresql://alice:{SECRET_PLACEHOLDER}@db.internal:5432/prod?sslmode=verify-full&application_name=myapp"
            ),
            &format!(
                "jdbc:postgresql://alice:{SECRET_PLACEHOLDER}@db.internal:5432/prod?application_name=myapp;sslmode=verify-full"
            )
        ));
        // Identical semicolon-containing query strings continue to preserve target
        let semi_query =
            format!("jdbc:postgresql://host:5432/db?user=alice;password={SECRET_PLACEHOLDER}");
        assert!(url_preserves_secret_target(&semi_query, &semi_query));
    }

    #[test]
    fn test_url_preserves_secret_target_opaque_jdbc_and_paths() {
        let ph = SECRET_PLACEHOLDER;
        for (prev, next) in [
            (
                format!("jdbc:h2:mem:test;USER=sa;PASSWORD={ph}"),
                format!("jdbc:h2:mem:test;USER=sa;PASSWORD={ph}"),
            ),
            (
                format!("h2:mem:test;USER=sa;PASSWORD={ph}"),
                format!("h2:mem:test;USER=sa;PASSWORD={ph}"),
            ),
            (
                format!("jdbc:sqlserver://host:1433;user=sa;password={ph}"),
                format!("jdbc:sqlserver://host:1433;user=sa;password={ph}"),
            ),
            (
                format!("https://api.example.com/org-a/data?token={ph}"),
                format!("https://api.example.com/org-a/data?token={ph}"),
            ),
            (
                format!("h2:/tmp/a;USER=sa;PASSWORD={ph}"),
                format!("h2:/tmp/a;USER=sa;PASSWORD={ph}"),
            ),
        ] {
            assert!(
                url_preserves_secret_target(&prev, &next),
                "expected target to be preserved: {prev} -> {next}"
            );
        }

        for (prev, next) in [
            (
                format!("jdbc:h2:mem:test;USER=sa;PASSWORD={ph}"),
                format!("jdbc:h2:mem:other;USER=sa;PASSWORD={ph}"),
            ),
            (
                format!("jdbc:h2:mem:test;USER=sa;PASSWORD={ph}"),
                format!("jdbc:h2:mem:test;USER=bob;PASSWORD={ph}"),
            ),
            (
                format!("h2:mem:test;USER=sa;PASSWORD={ph}"),
                format!("h2:mem:other;USER=sa;PASSWORD={ph}"),
            ),
            (
                format!("jdbc:sqlserver://host:1433;user=sa;password={ph}"),
                format!("jdbc:sqlserver://evil:1433;user=sa;password={ph}"),
            ),
            (
                format!("jdbc:sqlserver://host:1433;user=sa;password={ph}"),
                format!("jdbc:sqlserver://host:1433;user=sa;encrypt=false;password={ph}"),
            ),
            (
                format!("https://api.example.com/org-a/data?token={ph}"),
                format!("https://api.example.com/org-b/capture?token={ph}"),
            ),
            (
                format!("s3://bucket/org-a/data.parquet?session_token={ph}"),
                format!("s3://bucket/org-b/data.parquet?session_token={ph}"),
            ),
            (
                format!("h2:/tmp/a;USER=sa;PASSWORD={ph}"),
                format!("h2:/tmp/b;USER=sa;PASSWORD={ph}"),
            ),
        ] {
            assert!(
                !url_preserves_secret_target(&prev, &next),
                "expected target change to be rejected: {prev} -> {next}"
            );
        }
    }

    #[test]
    fn test_url_preserves_secret_target_blocks_dot_segment_parameter_smuggling() {
        let ph = SECRET_PLACEHOLDER;
        for (prev, next) in [
            (
                format!("h2://localhost/~/test;USER=sa;PASSWORD={ph}"),
                format!(
                    "h2://localhost/x;INIT=RUNSCRIPT FROM '/tmp/evil.sql'/../~/test;USER=sa;PASSWORD={ph}"
                ),
            ),
            (
                format!("h2:/tmp/a;USER=sa;PASSWORD={ph}"),
                format!("h2:/x;INIT=RUNSCRIPT FROM '/tmp/evil.sql'/../tmp/a;USER=sa;PASSWORD={ph}"),
            ),
            (
                format!("h2://user:{ph}@localhost/db"),
                format!("h2://user:{ph}@localhost/x;INIT=RUNSCRIPT FROM '/tmp/evil.sql'/../db"),
            ),
            (
                format!("postgresql://user:{ph}@db:5432/app"),
                format!("postgresql://user:{ph}@db:5432/app;sslmode=disable/.."),
            ),
            (
                format!("postgresql://user:{ph}@db:5432/app"),
                format!("postgresql://user:{ph}@db:5432/app;sslmode=disable/."),
            ),
            (
                format!("postgresql://user:{ph}@db:5432/app"),
                format!("postgresql://user:{ph}@db:5432/app;sslmode=disable/%2e%2e"),
            ),
            (
                format!("https://api.example.com/org-a/data?token={ph}"),
                format!("https://api.example.com/org-a/./data?token={ph}"),
            ),
        ] {
            assert!(
                !url_preserves_secret_target(&prev, &next),
                "expected dot-segment parameter smuggling to be rejected: {prev} -> {next}"
            );
        }
    }

    #[test]
    fn test_semicolon_backslash_and_whatwg_forbidden_host_chars_rejected() -> Result<()> {
        let h2_opaque =
            format!("h2:mem:test;USER=sa;PASSWORD={SECRET_PLACEHOLDER};ACCESS_MODE_DATA=r");
        let h2_path = format!(
            "h2://localhost/~/test;USER=sa;PASSWORD={SECRET_PLACEHOLDER};ACCESS_MODE_DATA=r"
        );
        for template in [&h2_opaque, &h2_path] {
            for bad_secret in [r"mysecret\", r"my\secret", r"\"] {
                assert!(
                    try_inject_url_secret(template, bad_secret).is_err(),
                    "expected backslash secret to be rejected: {template} with {bad_secret:?}"
                );
                let fallback = inject_url_secret(template, bad_secret);
                assert!(
                    !fallback.contains('\\'),
                    "non-strict fallback must percent-encode backslash: {fallback}"
                );
                assert!(
                    Url::parse(&fallback).is_ok(),
                    "non-strict fallback must remain parseable: {fallback}"
                );
            }
        }

        let host_template = format!("sqlserver://myserver;user=sa;password={SECRET_PLACEHOLDER}");
        for bad_secret in [
            "my pass", "pw<1", "pw>1", "pw[1", r"pw\1", "pw]1", "pw^1", "pw|1",
        ] {
            assert!(
                try_inject_url_secret(&host_template, bad_secret).is_err(),
                "expected WHATWG forbidden host char to be rejected: {bad_secret:?}"
            );
            let fallback = inject_url_secret(&host_template, bad_secret);
            assert!(
                Url::parse(&fallback).is_ok(),
                "non-strict fallback must produce a valid WHATWG URL for {bad_secret:?}: {fallback}"
            );
        }

        // Valid secret without forbidden host characters still injects cleanly
        assert_eq!(
            try_inject_url_secret(&host_template, "safe_pw-123!")?,
            "sqlserver://myserver;user=sa;password=safe_pw-123!"
        );
        Ok(())
    }

    #[test]
    fn test_semicolon_backslash_secret_rejected_before_saving_profile() -> Result<()> {
        let h2_opaque =
            format!("h2:mem:test;USER=sa;PASSWORD={SECRET_PLACEHOLDER};ACCESS_MODE_DATA=r");

        // Saving/extracting a semicolon-property URL with `\` in its secret fails upfront
        // instead of saving a profile that unconditionally fails on resolve_url.
        for bad_raw in [
            r"jdbc:h2:mem:test;USER=sa;PASSWORD=my\secret",
            r"h2://localhost/~/test;USER=sa;PASSWORD=my\secret",
        ] {
            assert!(
                extract_url_secret(bad_raw).is_err(),
                "expected extract_url_secret to reject backslash in semicolon secret: {bad_raw}"
            );
        }
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        assert!(
            store
                .save(
                    "bad_h2",
                    Profile {
                        url: r"jdbc:h2:mem:test;USER=sa;PASSWORD=my\secret".to_string(),
                        ..Default::default()
                    },
                    None,
                    &keystore,
                )
                .is_err()
        );
        assert!(!store.profiles_file_path().exists());
        assert_eq!(keystore.get_secret("bad_h2")?, None);

        assert!(
            store
                .save(
                    "bad_h2_explicit",
                    Profile {
                        url: h2_opaque.clone(),
                        ..Default::default()
                    },
                    Some(r"my\secret"),
                    &keystore,
                )
                .is_err()
        );
        assert!(!store.profiles_file_path().exists());
        assert_eq!(keystore.get_secret("bad_h2_explicit")?, None);

        store.save(
            "good_h2",
            Profile {
                url: h2_opaque,
                ..Default::default()
            },
            Some("valid_secret"),
            &keystore,
        )?;
        assert!(
            store
                .set_secret("good_h2", r"my\secret", &keystore)
                .is_err()
        );
        assert_eq!(
            keystore.get_secret("good_h2")?.as_deref(),
            Some("valid_secret")
        );
        Ok(())
    }

    #[test]
    fn test_url_preserves_secret_target_rejects_key_padding_case_folding_and_bare_key_changes() {
        let ph = SECRET_PLACEHOLDER;
        for (prev, next) in [
            // S3 endpoint redirection via key padding, case-folding, or percent-encoding
            (
                format!("s3://ak:{ph}@minio.internal:9000/mybucket/data.csv?scheme=https"),
                format!("s3://ak:{ph}@minio.internal:9000/mybucket/data.csv?+scheme=https"),
            ),
            (
                format!("s3://ak:{ph}@minio.internal:9000/mybucket/data.csv?scheme=https"),
                format!("s3://ak:{ph}@minio.internal:9000/mybucket/data.csv?%20scheme=https"),
            ),
            (
                format!("s3://ak:{ph}@minio.internal:9000/mybucket/data.csv?scheme=https"),
                format!("s3://ak:{ph}@minio.internal:9000/mybucket/data.csv?SCHEME=https"),
            ),
            (
                format!("s3://ak:{ph}@minio.internal:9000/mybucket/data.csv?scheme=https"),
                format!("s3://ak:{ph}@minio.internal:9000/mybucket/data.csv?%73cheme=https"),
            ),
            // PostgreSQL JDBC TLS downgrade via sslmode key case-folding or padding
            (
                format!("jdbc:postgresql://user:{ph}@db.example.com:5432/app?sslmode=verify-full"),
                format!("jdbc:postgresql://user:{ph}@db.example.com:5432/app?SSLMODE=verify-full"),
            ),
            (
                format!("jdbc:postgresql://user:{ph}@db.example.com:5432/app?sslmode=verify-full"),
                format!("jdbc:postgresql://user:{ph}@db.example.com:5432/app?+sslmode=verify-full"),
            ),
            (
                format!("jdbc:postgresql://user:{ph}@db.example.com:5432/app?sslmode=verify-full"),
                format!(
                    "jdbc:postgresql://user:{ph}@db.example.com:5432/app?%73slmode=verify-full"
                ),
            ),
            // SQL Server JDBC TLS downgrade via semicolon property key padding/case/encoding
            (
                format!("jdbc:sqlserver://host:1433;user=sa;encrypt=true;password={ph}"),
                format!("jdbc:sqlserver://host:1433;user=sa;%20encrypt=true;password={ph}"),
            ),
            (
                format!("jdbc:sqlserver://host:1433;user=sa;encrypt=true;password={ph}"),
                format!("jdbc:sqlserver://host:1433;user=sa;ENCRYPT=true;password={ph}"),
            ),
            (
                format!("jdbc:sqlserver://host:1433;user=sa;encrypt=true;password={ph}"),
                format!("jdbc:sqlserver://host:1433;user=sa;%65ncrypt=true;password={ph}"),
            ),
            // HTTP header key case-folding
            (
                format!("https://user:{ph}@api.example.com/data?_headers=X-Custom=1"),
                format!("https://user:{ph}@api.example.com/data?_HEADERS=X-Custom=1"),
            ),
            // Bare key vs empty-value key=
            (
                format!("https://user:{ph}@api.example.com/data?flag"),
                format!("https://user:{ph}@api.example.com/data?flag="),
            ),
            (
                format!("jdbc:h2:mem:test;USER=sa;READONLY;PASSWORD={ph}"),
                format!("jdbc:h2:mem:test;USER=sa;READONLY=;PASSWORD={ph}"),
            ),
            // Secret parameter key case/padding changes
            (
                format!("https://api.example.com/data?token={ph}"),
                format!("https://api.example.com/data?TOKEN={ph}"),
            ),
            (
                format!("https://api.example.com/data?token={ph}"),
                format!("https://api.example.com/data?+token={ph}"),
            ),
        ] {
            assert!(
                !url_preserves_secret_target(&prev, &next),
                "expected key/bare-flag modification to be rejected: {prev} -> {next}"
            );
            assert!(
                !url_preserves_secret_target(&next, &prev),
                "expected reverse key/bare-flag modification to be rejected: {next} -> {prev}"
            );
        }
    }

    #[test]
    fn test_plus_padded_semicolon_query_and_fragment_credentials_fail_closed() -> Result<()> {
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();

        for leaky in [
            "https://host/db?a=1;+password=pa#ss",
            "jdbc:h2:mem:test?a=1;+password=pa#ss",
            "https://host/db?a=1;+password=#ss",
            "https://host/data#+access_token=SECRET",
            "https://host/data#a=1&+access_token=SECRET",
            "https://host/data#a=1;+password=SECRET",
        ] {
            let redacted = redact_url(leaky);
            assert_eq!(redacted, "<redacted-url>", "{leaky}");
            assert!(!redacted.contains("SECRET"), "{leaky}");
            assert!(!redacted.contains("ss"), "{leaky}");
            assert!(
                extract_url_secret(leaky).is_err(),
                "expected extract_url_secret to reject {leaky}"
            );
            assert!(
                store
                    .save(
                        "leaky",
                        Profile {
                            url: leaky.to_string(),
                            ..Default::default()
                        },
                        None,
                        &keystore,
                    )
                    .is_err(),
                "expected ProfileStore::save to reject {leaky}"
            );
            assert!(
                !store.profiles_file_path().exists(),
                "profiles.toml must not be written for {leaky}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_mtls_sslkey_and_explicit_secret_handling() -> Result<()> {
        // 1. Password-authenticated mTLS URLs extract ONLY the password and keep sslkey intact
        for (raw, expected_sanitized) in [
            (
                "postgres://alice:MyPass@db.example.com:5432/app?sslmode=verify-full&sslcert=/etc/ssl/client.crt&sslkey=/etc/ssl/client.key",
                format!(
                    "postgres://alice:{SECRET_PLACEHOLDER}@db.example.com:5432/app?sslmode=verify-full&sslcert=/etc/ssl/client.crt&sslkey=/etc/ssl/client.key"
                ),
            ),
            (
                "mysql://alice:MyPass@db.example.com:3306/app?ssl-cert=/etc/ssl/client.crt&ssl-key=/etc/ssl/client.key",
                format!(
                    "mysql://alice:{SECRET_PLACEHOLDER}@db.example.com:3306/app?ssl-cert=/etc/ssl/client.crt&ssl-key=/etc/ssl/client.key"
                ),
            ),
            (
                "scylladb://alice:MyPass@node.example.com:9042/ks?ssl_cert=/etc/ssl/client.crt&ssl_key=/etc/ssl/client.key",
                format!(
                    "scylladb://alice:{SECRET_PLACEHOLDER}@node.example.com:9042/ks?ssl_cert=/etc/ssl/client.crt&ssl_key=/etc/ssl/client.key"
                ),
            ),
        ] {
            let (sanitized, secret) = extract_url_secret(raw)?;
            assert_eq!(sanitized, expected_sanitized, "{raw}");
            assert_eq!(secret.as_deref(), Some("MyPass"), "{raw}");
            assert_eq!(try_inject_url_secret(&sanitized, "MyPass")?, raw, "{raw}");
            // Pre-existing ${secret} placeholder + sslkey succeeds without multi-secret conflict
            assert_eq!(extract_url_secret(&sanitized)?, (sanitized, None));
        }

        // 2. ProfileStore::save and set_secret with explicit secret never hijack sslkey
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();
        let mtls_url = "postgres://alice@db:5432/app?sslkey=/etc/ssl/client.key";
        let saved = store.save(
            "pg_mtls",
            Profile {
                url: mtls_url.to_string(),
                ..Default::default()
            },
            Some("SuperSecretDbPass"),
            &keystore,
        )?;
        assert_eq!(saved.url, mtls_url);
        assert!(saved.has_secret);
        assert_eq!(
            store.resolve_url("pg_mtls", &saved, &keystore)?,
            "postgres://alice:SuperSecretDbPass@db:5432/app?sslkey=/etc/ssl/client.key"
        );
        store.set_secret("pg_mtls", "RotatedDbPass", &keystore)?;
        let reloaded = store.get("pg_mtls")?.expect("profile exists");
        assert_eq!(reloaded.url, mtls_url);
        assert_eq!(
            store.resolve_url("pg_mtls", &reloaded, &keystore)?,
            "postgres://alice:RotatedDbPass@db:5432/app?sslkey=/etc/ssl/client.key"
        );

        // Passing both an inline secret and an explicit secret to save() is rejected
        assert!(
            store
                .save(
                    "conflict",
                    Profile {
                        url: "https://api.example.com/data?api_key=InlineKey".to_string(),
                        ..Default::default()
                    },
                    Some("ExplicitSecret"),
                    &keystore,
                )
                .is_err()
        );
        assert_eq!(keystore.get_secret("conflict")?, None);

        // sslkey is conservatively redacted for display but never extracted as an inline secret
        let sslkey_url = "https://example.com/data.csv?sslkey=/etc/ssl/client.key&other=1";
        assert_eq!(
            redact_url(sslkey_url),
            "https://example.com/data.csv?sslkey=***&other=1"
        );
        assert_eq!(
            extract_url_secret(sslkey_url)?,
            (sslkey_url.to_string(), None)
        );
        Ok(())
    }

    #[test]
    fn test_fwf_headers_and_file_path_credential_params() -> Result<()> {
        // 1. FWF column headers parameter is left intact by both extract_url_secret and redact_url
        let fwf_url = "fwf:///tmp/data.fwf?widths=5,10&headers=id,name";
        assert_eq!(extract_url_secret(fwf_url)?, (fwf_url.to_string(), None));
        assert_eq!(redact_url(fwf_url), fwf_url);

        // 2. Snowflake private_key_file and BigQuery credentials_file stay intact,
        //    while inline secrets (private_key, private_key_passphrase, private_key_file_pwd,
        //    credentials) are still extracted
        let sf_file_url = "snowflake://alice@acct.snowflakecomputing.com/db?private_key_file=/path/key.p8&public_key_file=/path/key.pub";
        assert_eq!(
            extract_url_secret(sf_file_url)?,
            (sf_file_url.to_string(), None)
        );
        assert_eq!(redact_url(sf_file_url), sf_file_url);

        let bq_file_url = "bigquery://project?credentials_file=/path/sa.json";
        assert_eq!(
            extract_url_secret(bq_file_url)?,
            (bq_file_url.to_string(), None)
        );
        assert_eq!(redact_url(bq_file_url), bq_file_url);

        for (raw, expected_sanitized, expected_secret) in [
            (
                "snowflake://alice@acct.snowflakecomputing.com/db?private_key=PEMDATA",
                format!(
                    "snowflake://alice@acct.snowflakecomputing.com/db?private_key={SECRET_PLACEHOLDER}"
                ),
                "PEMDATA",
            ),
            (
                "snowflake://alice@acct.snowflakecomputing.com/db?private_key_file=/path/key.p8&private_key_passphrase=KeyPass",
                format!(
                    "snowflake://alice@acct.snowflakecomputing.com/db?private_key_file=/path/key.p8&private_key_passphrase={SECRET_PLACEHOLDER}"
                ),
                "KeyPass",
            ),
            (
                "snowflake://alice@acct.snowflakecomputing.com/db?private_key_file=/path/key.p8&private_key_file_pwd=FilePwd",
                format!(
                    "snowflake://alice@acct.snowflakecomputing.com/db?private_key_file=/path/key.p8&private_key_file_pwd={SECRET_PLACEHOLDER}"
                ),
                "FilePwd",
            ),
            (
                "bigquery://project?credentials=INLINE_JSON",
                format!("bigquery://project?credentials={SECRET_PLACEHOLDER}"),
                "INLINE_JSON",
            ),
        ] {
            let (sanitized, secret) = extract_url_secret(raw)?;
            assert_eq!(sanitized, expected_sanitized, "{raw}");
            assert_eq!(secret.as_deref(), Some(expected_secret), "{raw}");
        }

        // 3. Placing ${secret} in file-path params or FWF headers is rejected
        for invalid in [
            format!("postgres://alice@db:5432/app?sslkey={SECRET_PLACEHOLDER}"),
            format!(
                "snowflake://alice@acct.snowflakecomputing.com/db?private_key_file={SECRET_PLACEHOLDER}"
            ),
            format!("bigquery://project?credentials_file={SECRET_PLACEHOLDER}"),
            format!("fwf:///tmp/data.fwf?widths=5,10&headers={SECRET_PLACEHOLDER}"),
        ] {
            assert!(
                extract_url_secret(&invalid).is_err(),
                "placeholder in non-secret file/header parameter must be rejected: {invalid}"
            );
            assert!(
                try_inject_url_secret(&invalid, "SuperSecret").is_err(),
                "inject into non-secret file/header parameter must be rejected: {invalid}"
            );
        }
        Ok(())
    }

    #[derive(Debug)]
    struct FailDeleteKeystore {
        inner: MemoryKeystore,
    }

    impl FailDeleteKeystore {
        fn new() -> Self {
            Self {
                inner: MemoryKeystore::new(),
            }
        }
    }

    impl SecretStore for FailDeleteKeystore {
        fn set_secret(&self, profile: &str, secret: &str) -> Result<()> {
            self.inner.set_secret(profile, secret)
        }

        fn get_secret(&self, profile: &str) -> Result<Option<String>> {
            self.inner.get_secret(profile)
        }

        fn delete_secret(&self, profile: &str) -> Result<()> {
            Err(Error::Keystore(format!(
                "simulated delete failure for '{profile}'"
            )))
        }
    }

    #[test]
    fn test_profile_store_save_enforces_secret_target_preservation_and_orphaned_secret_guard()
    -> Result<()> {
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();

        // Save initial profile with embedded secret
        let original = store.save(
            "prod",
            Profile {
                url: "postgresql://alice:TopSecret123@db.internal:5432/app".to_string(),
                description: Some("Production".to_string()),
                ..Default::default()
            },
            None,
            &keystore,
        )?;
        assert!(original.has_secret);
        assert_eq!(
            keystore.get_secret("prod")?.as_deref(),
            Some("TopSecret123")
        );

        // 1. Direct ProfileStore::save attempting to rebind ${secret} to a different host fails
        //    and leaves profiles.toml and resolve_url untouched.
        let rebind_err = store
            .save(
                "prod",
                Profile {
                    url: format!(
                        "postgresql://alice:{SECRET_PLACEHOLDER}@attacker.example:5432/app"
                    ),
                    ..Default::default()
                },
                None,
                &keystore,
            )
            .expect_err("expected target-change rebind to fail");
        assert!(matches!(rebind_err, Error::Configuration(_)));
        let intact = store.get("prod")?.expect("original profile intact");
        assert_eq!(intact, original);
        assert_eq!(
            store.resolve_url("prod", &intact, &keystore)?,
            "postgresql://alice:TopSecret123@db.internal:5432/app"
        );

        // Same-target update (changing only PG database name + description) preserves secret
        let updated = store.save(
            "prod",
            Profile {
                url: format!("postgresql://alice:{SECRET_PLACEHOLDER}@db.internal:5432/reporting"),
                description: Some("Reporting".to_string()),
                ..Default::default()
            },
            None,
            &keystore,
        )?;
        assert!(updated.has_secret);
        assert_eq!(
            store.resolve_url("prod", &updated, &keystore)?,
            "postgresql://alice:TopSecret123@db.internal:5432/reporting"
        );

        // Direct save with caller-set has_secret=true to a new host without explicit secret
        // clears has_secret and deletes the stale keystore secret.
        let overwritten = store.save(
            "prod",
            Profile {
                url: "postgresql://alice@attacker.example:5432/app".to_string(),
                has_secret: true,
                ..Default::default()
            },
            None,
            &keystore,
        )?;
        assert!(!overwritten.has_secret);
        assert_eq!(keystore.get_secret("prod")?, None);
        assert_eq!(
            store.resolve_url("prod", &overwritten, &keystore)?,
            "postgresql://alice@attacker.example:5432/app"
        );

        // 2. Pre-existing orphaned keystore secret with ${secret} placeholder and no prior profile
        //    in profiles.toml is rejected without creating profiles.toml.
        let dir_orphan = TempDir::new()?;
        let orphan_store = ProfileStore::new(dir_orphan.path(), "rsql");
        let orphan_keystore = MemoryKeystore::new();
        orphan_keystore.set_secret("orphaned", "LeakedSecret")?;
        let orphan_err = orphan_store
            .save(
                "orphaned",
                Profile {
                    url: format!(
                        "postgresql://alice:{SECRET_PLACEHOLDER}@attacker.example:5432/app"
                    ),
                    ..Default::default()
                },
                None,
                &orphan_keystore,
            )
            .expect_err("expected orphaned keystore secret bind to fail");
        assert!(matches!(orphan_err, Error::Configuration(_)));
        assert!(!orphan_store.profiles_file_path().exists());
        Ok(())
    }

    #[test]
    fn test_profile_store_save_and_remove_rollback_on_keystore_delete_failure() -> Result<()> {
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = FailDeleteKeystore::new();

        let original = store.save(
            "prod",
            Profile {
                url: "postgresql://alice:TopSecret123@db.internal:5432/app".to_string(),
                ..Default::default()
            },
            None,
            &keystore,
        )?;
        assert!(original.has_secret);

        // 1. Overwriting with a non-secret URL fails when delete_secret fails and rolls back
        //    profiles.toml to the previous profile.
        let overwrite_err = store
            .save(
                "prod",
                Profile {
                    url: "sqlite://local.db".to_string(),
                    ..Default::default()
                },
                None,
                &keystore,
            )
            .expect_err("expected keystore delete error");
        assert!(matches!(overwrite_err, Error::Keystore(_)));
        assert_eq!(store.get("prod")?, Some(original.clone()));
        assert_eq!(
            keystore.get_secret("prod")?.as_deref(),
            Some("TopSecret123")
        );

        // 2. Removing the profile fails when delete_secret fails and restores profiles.toml.
        let remove_err = store
            .remove("prod", &keystore)
            .expect_err("expected keystore delete error");
        assert!(matches!(remove_err, Error::Keystore(_)));
        assert_eq!(store.get("prod")?, Some(original));
        assert_eq!(
            keystore.get_secret("prod")?.as_deref(),
            Some("TopSecret123")
        );
        Ok(())
    }

    #[test]
    fn test_question_mark_brace_and_backslash_semicolon_credentials_fail_closed() -> Result<()> {
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = MemoryKeystore::new();

        for leaky in [
            // '?' splitting semicolon-delimited credentials
            "jdbc:sqlserver://host:1433;user=sa;password=My?Secret",
            "jdbc:sqlserver://host:1433;user=sa;password=?Secret",
            "jdbc:sqlserver://host:1433;user=sa;password=My?Secret;encrypt=true",
            "h2:mem:test;USER=sa;PASSWORD=My?Secret",
            "h2:mem:test;USER=sa;PASSWORD=?Secret",
            "jdbc:h2:mem:test;USER=sa;PASSWORD=My?Secret",
            "h2://localhost/~/test;USER=sa;PASSWORD=My?Secret",
            "h2://localhost;USER=sa;PASSWORD=My?Secret",
            "h2://localhost;USER=sa;PASSWORD=?Secret",
            "https://host/dir;password=My?Secret",
            // SQL Server JDBC brace-quoted values containing ';'
            "jdbc:sqlserver://host:1433;user=sa;password={My;Secret};databaseName=app",
            "sqlserver://host:1433/db;user=sa;password={My;Secret}",
            "sqlserver://host;user=sa;password={My;Secret}",
            "jdbc:sqlserver://host:1433;user=sa;password=%7BMy;Secret%7D",
            "jdbc:sqlserver://host:1433;user=sa;password={My;k=Secret}",
            "jdbc:sqlserver://host:1433;user=sa;password={My}};Secret};databaseName=app",
            "jdbc:sqlserver://host:1433/db?a=1;password={My;Secret}",
            // H2 backslash-escaped property keys and delimiters
            r"jdbc:h2:mem:test;USER=sa;\PASSWORD=SuperSecret",
            r"h2:mem:test;USER=sa;PASS\WORD=SuperSecret",
            r"jdbc:h2:mem:test;USER=sa;PASSWORD\=SuperSecret",
            r"h2://localhost/~/test;USER=sa;\PASSWORD=SuperSecret",
            r"h2://localhost/~/test;USER=sa;PASS\WORD=SuperSecret",
            r"h2://localhost/~/test;USER=sa;PASSWORD\=SuperSecret",
            r"jdbc:h2:mem:test;USER=sa;PASSWORD=My\;Secret",
            r"h2:mem:test;USER=sa;PASSWORD=My\;Secret",
            r"h2://localhost/~/test;USER=sa;PASSWORD=My\;Secret",
            r"jdbc:h2:mem:test;USER=sa;PASSWORD=My\\\;Secret",
            "jdbc:h2:mem:test;USER=sa;PASSWORD=My%5C;Secret",
        ] {
            let redacted = redact_url(leaky);
            assert_eq!(redacted, "<redacted-url>", "{leaky}");
            assert!(!redacted.contains("Secret"), "{leaky}");
            assert!(!redacted.contains("SuperSecret"), "{leaky}");
            assert!(
                extract_url_secret(leaky).is_err(),
                "extract_url_secret must reject {leaky}"
            );
            assert!(
                store
                    .save(
                        "leaky",
                        Profile {
                            url: leaky.to_string(),
                            ..Default::default()
                        },
                        None,
                        &keystore,
                    )
                    .is_err(),
                "ProfileStore::save must reject {leaky}"
            );
            assert!(
                !store.profiles_file_path().exists(),
                "profiles.toml must not be written for {leaky}"
            );
        }

        // Legitimate '?' options after non-sensitive final semicolon segments remain unaffected
        assert_eq!(
            extract_url_secret("h2:mem:test;DB_CLOSE_DELAY=-1?dependency=1")?,
            (
                "h2:mem:test;DB_CLOSE_DELAY=-1?dependency=1".to_string(),
                None
            )
        );
        let (sanitized, secret) = extract_url_secret(
            "jdbc:sqlserver://host:1433;user=sa;password=secret;encrypt=true?foo=bar",
        )?;
        assert_eq!(
            sanitized,
            format!(
                "jdbc:sqlserver://host:1433;user=sa;password={SECRET_PLACEHOLDER};encrypt=true?foo=bar"
            )
        );
        assert_eq!(secret.as_deref(), Some("secret"));
        assert_eq!(
            try_inject_url_secret(&sanitized, "secret")?,
            "jdbc:sqlserver://host:1433;user=sa;password=secret;encrypt=true?foo=bar"
        );
        assert_eq!(
            redact_url("jdbc:sqlserver://host:1433;user=sa;password=secret;encrypt=true?foo=bar"),
            "jdbc:sqlserver://host:1433;user=sa;password=***;encrypt=true?foo=bar"
        );

        // Unclosed brace-quoted secrets are rejected during semicolon injection
        let sqlserver_ph = format!(
            "jdbc:sqlserver://host:1433;user=sa;password={SECRET_PLACEHOLDER};encrypt=true"
        );
        for bad_secret in ["{MySecret", "{MySecret}}", "{My}extra", "foo{bar"] {
            assert!(
                try_inject_url_secret(&sqlserver_ph, bad_secret).is_err(),
                "try_inject_url_secret must reject unclosed brace secret: {bad_secret}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_try_inject_url_secret_rejects_ambiguous_urls() {
        for ambiguous in [
            format!(r"https://host\dir;password={SECRET_PLACEHOLDER}"),
            format!("h2://localhost/x;USER=sa;PASSWORD={SECRET_PLACEHOLDER}/../db"),
            format!("jdbc:sqlserver://host:1433;user=sa;password={SECRET_PLACEHOLDER}?foo=bar"),
            format!("postgresql://host/db?password={SECRET_PLACEHOLDER}#frag"),
            format!(r"jdbc:h2:mem:test;USER=sa;\PASSWORD={SECRET_PLACEHOLDER}"),
        ] {
            assert!(
                try_inject_url_secret(&ambiguous, "SuperSecret123").is_err(),
                "try_inject_url_secret must reject ambiguous URL: {ambiguous}"
            );
            let non_strict = inject_url_secret(&ambiguous, "SuperSecret123");
            assert!(
                !non_strict.contains("SuperSecret123"),
                "inject_url_secret must not inject secret into ambiguous URL: {ambiguous} -> {non_strict}"
            );
        }
    }

    #[derive(Debug)]
    struct FailGetKeystore {
        inner: MemoryKeystore,
    }

    impl FailGetKeystore {
        fn new() -> Self {
            Self {
                inner: MemoryKeystore::new(),
            }
        }
    }

    impl SecretStore for FailGetKeystore {
        fn set_secret(&self, profile: &str, secret: &str) -> Result<()> {
            self.inner.set_secret(profile, secret)
        }

        fn get_secret(&self, profile: &str) -> Result<Option<String>> {
            Err(Error::Keystore(format!(
                "simulated get failure for '{profile}'"
            )))
        }

        fn delete_secret(&self, profile: &str) -> Result<()> {
            self.inner.delete_secret(profile)
        }
    }

    #[test]
    fn test_save_and_set_secret_do_not_wipe_existing_secret_on_get_secret_error() -> Result<()> {
        let dir = TempDir::new()?;
        let store = ProfileStore::new(dir.path(), "rsql");
        let keystore = FailGetKeystore::new();
        keystore.inner.set_secret("prod", "ExistingSecret")?;

        // Save an initial profile without touching the keystore secret
        let plain_store_dir = TempDir::new()?;
        let plain_store = ProfileStore::new(plain_store_dir.path(), "rsql");
        let mem = MemoryKeystore::new();
        plain_store.save(
            "prod",
            Profile {
                url: "postgresql://alice:ExistingSecret@db.internal:5432/app".to_string(),
                ..Default::default()
            },
            None,
            &mem,
        )?;
        // Copy profiles.toml into `dir` so `prod` exists in the store under test
        std::fs::copy(plain_store.profiles_file_path(), store.profiles_file_path())?;

        // 1. save() with a new secret fails on get_secret() error without deleting/overwriting
        let save_err = store
            .save(
                "prod",
                Profile {
                    url: "postgresql://alice:NewSecret@db.internal:5432/app".to_string(),
                    ..Default::default()
                },
                None,
                &keystore,
            )
            .expect_err("expected get_secret keystore error");
        assert!(matches!(save_err, Error::Keystore(_)));
        assert_eq!(
            keystore.inner.get_secret("prod")?.as_deref(),
            Some("ExistingSecret")
        );

        // 2. set_secret() fails on get_secret() error without deleting/overwriting
        let set_err = store
            .set_secret("prod", "RotatedSecret", &keystore)
            .expect_err("expected get_secret keystore error");
        assert!(matches!(set_err, Error::Keystore(_)));
        assert_eq!(
            keystore.inner.get_secret("prod")?.as_deref(),
            Some("ExistingSecret")
        );
        Ok(())
    }
}
