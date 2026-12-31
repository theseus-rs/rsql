use crate::{Error, Result};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use std::borrow::Cow;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::path::{MAIN_SEPARATOR_STR, Path, PathBuf};
use url::Url;

const FILE_URL_PATH_ENCODE_SET: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'%')
    .add(b'?')
    .add(b'<')
    .add(b'>')
    .add(b'\\')
    .add(b'`')
    .add(b'{')
    .add(b'}');

/// Formats a local filesystem `path` as a valid `{scheme}://...` driver URL that round-trips
/// cleanly through [`UrlExtension::to_file`] on all platforms (including Windows drive paths and
/// relative paths).
#[must_use]
pub fn file_path_to_url(scheme: &str, path: &Path, query: &str) -> String {
    let resolved_path: Cow<'_, Path> = if path.is_relative() && scheme.eq_ignore_ascii_case("file")
    {
        std::env::current_dir().map_or(Cow::Borrowed(path), |cwd| Cow::Owned(cwd.join(path)))
    } else {
        Cow::Borrowed(path)
    };
    let raw_cow = resolved_path.to_string_lossy();
    #[cfg(target_os = "windows")]
    let raw: Cow<'_, str> = Cow::Owned(raw_cow.replace('\\', "/"));
    #[cfg(not(target_os = "windows"))]
    let raw: Cow<'_, str> = raw_cow;
    let encoded = utf8_percent_encode(raw.as_ref(), FILE_URL_PATH_ENCODE_SET).to_string();
    let bytes = raw.as_bytes();
    let is_windows_drive_abs = bytes.len() >= 3
        && bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
        && bytes.get(2) == Some(&b'/');
    let url_base = if encoded.starts_with('/') {
        format!("{scheme}://{encoded}")
    } else if is_windows_drive_abs || scheme.eq_ignore_ascii_case("file") {
        format!("{scheme}:///{encoded}")
    } else {
        format!("{scheme}:{encoded}")
    };
    if query.is_empty() {
        url_base
    } else {
        format!("{url_base}?{query}")
    }
}

/// Percent-decodes a URL component (such as a username or password) into UTF-8.
#[must_use]
pub fn percent_decode(value: &str) -> Cow<'_, str> {
    percent_decode_str(value).decode_utf8_lossy()
}

/// Validates that a URL scheme override is strictly `"http"` or `"https"`.
///
/// # Errors
///
/// Returns [`ErrorKind::InvalidUrl`](crate::ErrorKind::InvalidUrl) if `scheme` is neither
/// `"http"` nor `"https"`.
pub fn validate_http_scheme(scheme: &str) -> Result<&str> {
    if matches!(scheme, "http" | "https") {
        Ok(scheme)
    } else {
        Err(Error::invalid_url(format!(
            "Invalid scheme '{scheme}': expected 'http' or 'https'"
        )))
    }
}

const SENSITIVE_EXACT_KEYS: &[&str] = &[
    "password",
    "pass",
    "passwd",
    "passcode",
    "pwd",
    "secret",
    "token",
    "access_token",
    "session_token",
    "refresh_token",
    "id_token",
    "auth_token",
    "oauth_token",
    "api_key",
    "api-key",
    "apikey",
    "x-api-key",
    "x_api_key",
    "bearer",
    "jwt",
    "credential",
    "credentials",
    "access_key",
    "access-key",
    "accesskey",
    "aws_access_key_id",
    "sig",
    "signature",
    "sslkey",
    "ssl_key",
    "ssl-key",
    "private_key",
    "private-key",
    "privatekey",
    "private_key_passphrase",
    "passphrase",
    "auth",
    "authorization",
    "proxy-authorization",
    "proxy_authorization",
    "cookie",
    "set-cookie",
    "_headers",
    "headers",
    "header",
    "client_secret",
    "client_assertion",
    "sas",
    "sas_token",
    "sharedaccesskey",
    "accountkey",
    "account_key",
    "account-key",
    "aws_secret_access_key",
    "aws_session_token",
    "x_amz_security_token",
    "x-amz-security-token",
    "secret_access_key",
    "secretkey",
    "session_key",
    "session-key",
    "signing_key",
    "signing-key",
    "encryption_key",
    "encryption-key",
    "master_key",
    "masterkey",
    "keystorepass",
    "truststorepass",
];

const SENSITIVE_SUBSTRINGS: &[&str] = &[
    "password",
    "passwd",
    "_pwd_",
    "-pwd-",
    ".pwd.",
    "keystorepass",
    "truststorepass",
    "keystore_pass",
    "truststore_pass",
    "secret",
    "token",
    "passphrase",
    "apikey",
    "api_key",
    "api-key",
    "credential",
    "private_key",
    "private-key",
    "access_key",
    "access-key",
    "sharedaccesskey",
    "shared_access_key",
    "accountkey",
    "account_key",
    "account-key",
    "session_key",
    "session-key",
    "signing_key",
    "signing-key",
    "encryption_key",
    "encryption-key",
    "signature",
    "authorization",
];

fn is_file_path_query_key(lower: &str) -> bool {
    matches!(
        lower,
        "sslkeyfile" | "keyfile" | "passfile" | "pgpassfile" | "credentialsfile" | "privatekeyfile"
    ) || ["_file", "-file", ".file", "_path", "-path", ".path"]
        .iter()
        .any(|suffix| lower.ends_with(suffix))
}

/// Returns `true` if a URL query parameter key commonly carries credentials or secrets.
///
/// Excludes local file-path parameters ending in `_file`/`-file`/`.file`/`_path`/`-path`/`.path`
/// (such as `private_key_file` or `credentials_file`), while still matching inline secret or
/// password/passphrase parameters (such as `private_key`, `private_key_passphrase`,
/// `private_key_file_pwd`, or `credentials`).
#[must_use]
pub fn is_sensitive_query_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if is_file_path_query_key(&lower) {
        return false;
    }
    SENSITIVE_EXACT_KEYS.contains(&lower.as_str())
        || lower
            .strip_suffix("pwd")
            .is_some_and(|prefix| matches!(prefix.as_bytes().last(), Some(b'_' | b'-' | b'.')))
        || SENSITIVE_SUBSTRINGS
            .iter()
            .any(|needle| lower.contains(needle))
}

fn is_sensitive_query_key_for_scheme(scheme: &str, key: &str) -> bool {
    if scheme.eq_ignore_ascii_case("fwf") && key.eq_ignore_ascii_case("headers") {
        return false;
    }
    is_sensitive_query_key(key)
}

/// Returns `true` if `ip` belongs to a loopback, private, link-local (including cloud IMDS),
/// unspecified, multicast, documentation, benchmarking, or reserved address range.
#[must_use]
pub const fn is_private_or_reserved_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_private_or_reserved_ipv4(v4),
        IpAddr::V6(v6) => is_private_or_reserved_ipv6(v6),
    }
}

const fn is_private_or_reserved_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    a == 0 // 0.0.0.0/8 ("this network")
        || a == 10 // 10.0.0.0/8 (RFC 1918)
        || (a == 100 && (b & 0xc0) == 64) // 100.64.0.0/10 (RFC 6598 CGNAT)
        || a == 127 // 127.0.0.0/8 (loopback)
        || (a == 169 && b == 254) // 169.254.0.0/16 (link-local / cloud IMDS)
        || (a == 172 && (b & 0xf0) == 16) // 172.16.0.0/12 (RFC 1918)
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 (IETF protocol assignments)
        || (a == 192 && b == 0 && c == 2) // 192.0.2.0/24 (TEST-NET-1)
        || (a == 192 && b == 168) // 192.168.0.0/16 (RFC 1918)
        || (a == 198 && (b & 0xfe) == 18) // 198.18.0.0/15 (benchmarking)
        || (a == 198 && b == 51 && c == 100) // 198.51.100.0/24 (TEST-NET-2)
        || (a == 203 && b == 0 && c == 113) // 203.0.113.0/24 (TEST-NET-3)
        || a >= 224 // 224.0.0.0/4 (multicast) & 240.0.0.0/4 (reserved/broadcast)
}

const fn is_private_or_reserved_ipv6(v6: Ipv6Addr) -> bool {
    let segments = v6.segments();
    if v6.is_unspecified() || v6.is_loopback() || v6.is_multicast() {
        return true;
    }
    // IPv4-mapped (::ffff:a.b.c.d)
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_private_or_reserved_ipv4(v4);
    }
    // IPv4-translated (::ffff:0:0:0/96, RFC 2765 / RFC 6890 non-global)
    if segments[0] == 0
        && segments[1] == 0
        && segments[2] == 0
        && segments[3] == 0
        && segments[4] == 0xffff
        && segments[5] == 0
    {
        return true;
    }
    // Deprecated IPv4-compatible (::a.b.c.d)
    if segments[0] == 0
        && segments[1] == 0
        && segments[2] == 0
        && segments[3] == 0
        && segments[4] == 0
        && segments[5] == 0
    {
        return true;
    }
    // NAT64 well-known (64:ff9b::/96) and local-use (64:ff9b:1::/48)
    if segments[0] == 0x0064 && segments[1] == 0xff9b {
        let embedded = Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            (segments[6] & 0xff) as u8,
            (segments[7] >> 8) as u8,
            (segments[7] & 0xff) as u8,
        );
        return segments[2] == 0x0001 || is_private_or_reserved_ipv4(embedded);
    }
    // Discard-only (100::/64)
    if segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0 {
        return true;
    }
    // Teredo (2001:0000::/32), Benchmarking (2001:0002::/48),
    // ORCHIDv1/ORCHIDv2 (2001:0010::/28, 2001:0020::/28), Documentation (2001:db8::/32)
    if segments[0] == 0x2001
        && (segments[1] == 0x0000
            || (segments[1] == 0x0002 && segments[2] == 0x0000)
            || matches!(segments[1] & 0xfff0, 0x0010 | 0x0020)
            || segments[1] == 0x0db8)
    {
        return true;
    }
    // 6to4 transition space (2002::/16, RFC 7526 deprecated)
    if segments[0] == 0x2002 {
        return true;
    }
    // Unique local (fc00::/7), link-local (fe80::/10), and deprecated site-local (fec0::/10)
    (segments[0] & 0xfe00) == 0xfc00
        || (segments[0] & 0xffc0) == 0xfe80
        || (segments[0] & 0xffc0) == 0xfec0
}

/// Validates that `host` is permitted for outbound connections and resolves its socket addresses.
///
/// When `allow_private` is `false`, rejects `"localhost"`, `*.localhost`, and any literal or
/// DNS-resolved address matching [`is_private_or_reserved_ip`].
///
/// # Errors
///
/// Returns [`ErrorKind::InvalidUrl`](crate::ErrorKind::InvalidUrl) if `host` is blocked by SSRF
/// policy, or [`ErrorKind::IoError`](crate::ErrorKind::IoError) if DNS resolution fails.
pub fn resolve_and_validate_host_sync(
    host: &str,
    port: u16,
    allow_private: bool,
) -> Result<Vec<SocketAddr>> {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.is_empty() {
        return Err(Error::invalid_url("Host cannot be empty"));
    }

    if !allow_private {
        let lower = trimmed.to_ascii_lowercase();
        if lower == "localhost"
            || lower.ends_with(".localhost")
            || lower == "localhost."
            || lower.ends_with(".localhost.")
        {
            return Err(Error::invalid_url(format!(
                "Outbound request to localhost '{trimmed}' is blocked (pass allow_private_ips=true to opt in)"
            )));
        }
        if let Ok(ip) = trimmed.parse::<IpAddr>() {
            if is_private_or_reserved_ip(ip) {
                return Err(Error::invalid_url(format!(
                    "Outbound request to private or reserved IP address '{ip}' is blocked (pass allow_private_ips=true to opt in)"
                )));
            }
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
    } else if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let addrs: Vec<SocketAddr> = (trimmed, port)
        .to_socket_addrs()
        .map_err(|error| Error::io(format!("Failed to resolve host '{trimmed}': {error}")))?
        .collect();

    if addrs.is_empty() {
        return Err(Error::io(format!(
            "No addresses resolved for host '{trimmed}'"
        )));
    }

    if !allow_private {
        for addr in &addrs {
            if is_private_or_reserved_ip(addr.ip()) {
                return Err(Error::invalid_url(format!(
                    "Outbound request to host '{trimmed}' resolved to private or reserved IP '{}' and is blocked (pass allow_private_ips=true to opt in)",
                    addr.ip()
                )));
            }
        }
    }

    Ok(addrs)
}

/// Asynchronous version of [`resolve_and_validate_host_sync`] that offloads DNS resolution onto
/// Tokio's blocking thread pool.
///
/// # Errors
///
/// Returns an error if `host` is blocked by SSRF policy or DNS resolution fails.
#[cfg(not(target_family = "wasm"))]
pub async fn resolve_and_validate_host(
    host: &str,
    port: u16,
    allow_private: bool,
) -> Result<Vec<SocketAddr>> {
    let host_owned = host.to_string();
    tokio::task::spawn_blocking(move || {
        resolve_and_validate_host_sync(&host_owned, port, allow_private)
    })
    .await
    .map_err(|error| Error::io(format!("Host resolution task failed: {error}")))?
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

fn decode_semicolon_component(raw: &str, form_decode: bool) -> String {
    if form_decode {
        decode_query_component(raw)
    } else {
        percent_decode(raw).into_owned()
    }
}

fn is_sensitive_property_key(scheme: &str, raw_key: &str, form_decode: bool) -> bool {
    let decoded = decode_semicolon_component(raw_key, form_decode);
    let trimmed = decoded.trim();
    is_property_key(trimmed) && is_sensitive_query_key_for_scheme(scheme, trimmed)
}

fn semicolon_segments_have_sensitive_property(
    scheme: &str,
    input: &str,
    form_decode: bool,
) -> bool {
    input.split(';').skip(1).any(|segment| {
        segment
            .split_once('=')
            .is_some_and(|(key, _value)| is_sensitive_property_key(scheme, key, form_decode))
    })
}

fn final_semicolon_segment_is_sensitive(scheme: &str, input: &str) -> bool {
    input.split(';').skip(1).last().is_some_and(|segment| {
        segment
            .split_once('=')
            .is_some_and(|(key, _value)| is_sensitive_property_key(scheme, key, false))
    })
}

fn unescape_backslash(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            } else {
                out.push('\\');
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn ends_with_odd_backslashes(value: &str) -> bool {
    !value
        .bytes()
        .rev()
        .take_while(|&b| b == b'\\')
        .count()
        .is_multiple_of(2)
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

fn candidate_has_escaped_sensitive_key(scheme: &str, candidate: &str) -> bool {
    let before_eq = candidate.split_once('=').map_or(candidate, |(key, _)| key);
    if !before_eq.contains('\\') {
        return false;
    }
    let unescaped = unescape_backslash(candidate);
    unescaped.split_once('=').is_some_and(|(key, _value)| {
        let trimmed = key.trim();
        is_property_key(trimmed) && is_sensitive_query_key_for_scheme(scheme, trimmed)
    })
}

fn segment_has_escaped_sensitive_key(scheme: &str, segment: &str, form_decode: bool) -> bool {
    let decoded = decode_semicolon_component(segment, form_decode);
    if !segment.contains('\\') && !decoded.contains('\\') {
        return false;
    }
    if candidate_has_escaped_sensitive_key(scheme, &decoded) {
        return true;
    }
    let raw_before_eq = segment.split_once('=').map_or(segment, |(key, _)| key);
    if raw_before_eq.contains('\\') {
        let unescaped_raw = unescape_backslash(segment);
        let decoded_unescaped = decode_semicolon_component(&unescaped_raw, form_decode);
        if decoded_unescaped
            .split_once('=')
            .is_some_and(|(key, _value)| {
                let trimmed = key.trim();
                is_property_key(trimmed) && is_sensitive_query_key_for_scheme(scheme, trimmed)
            })
        {
            return true;
        }
    }
    false
}

fn semicolon_segments_have_ambiguous_syntax(scheme: &str, input: &str, form_decode: bool) -> bool {
    if !input.contains(';') {
        return false;
    }
    let mut segments = input.split(';').skip(1).peekable();
    while let Some(segment) = segments.next() {
        let has_next = segments.peek().is_some();
        if segment_has_escaped_sensitive_key(scheme, segment, form_decode) {
            return true;
        }
        if has_next
            && let Some((key, value)) = segment.split_once('=')
            && is_sensitive_property_key(scheme, key, form_decode)
        {
            let decoded_value = decode_semicolon_component(value, form_decode);
            if value_has_unclosed_brace(value)
                || value_has_unclosed_brace(&decoded_value)
                || ends_with_odd_backslashes(value)
                || ends_with_odd_backslashes(&decoded_value)
            {
                return true;
            }
        }
    }
    false
}

fn query_has_ambiguous_semicolon_credentials(scheme: &str, query: &str) -> bool {
    query.split('&').any(|part| {
        part.contains(';')
            && !leading_query_key_is_sensitive(scheme, part)
            && semicolon_segments_have_ambiguous_syntax(scheme, part, true)
    })
}

fn has_ambiguous_semicolon_credentials(
    parsed: &Url,
    raw_host: Option<&str>,
    raw_path: &str,
) -> bool {
    let scheme = parsed.scheme();
    if semicolon_segments_have_ambiguous_syntax(scheme, parsed.path(), false)
        || semicolon_segments_have_ambiguous_syntax(scheme, raw_path, false)
        || parsed
            .host_str()
            .is_some_and(|host| semicolon_segments_have_ambiguous_syntax(scheme, host, false))
        || raw_host
            .is_some_and(|host| semicolon_segments_have_ambiguous_syntax(scheme, host, false))
        || parsed
            .query()
            .is_some_and(|query| query_has_ambiguous_semicolon_credentials(scheme, query))
    {
        return true;
    }

    parsed.query().is_some()
        && (final_semicolon_segment_is_sensitive(scheme, parsed.path())
            || final_semicolon_segment_is_sensitive(scheme, raw_path)
            || (parsed.path().is_empty()
                && raw_path.is_empty()
                && (parsed
                    .host_str()
                    .is_some_and(|host| final_semicolon_segment_is_sensitive(scheme, host))
                    || raw_host
                        .is_some_and(|host| final_semicolon_segment_is_sensitive(scheme, host)))))
}

fn path_has_sensitive_semicolon_property(scheme: &str, path: &str) -> bool {
    semicolon_segments_have_sensitive_property(scheme, path, false)
}

fn query_has_sensitive_semicolon_property(scheme: &str, query: &str) -> bool {
    semicolon_segments_have_sensitive_property(scheme, query, true)
}

fn fragment_has_sensitive_key_value(scheme: &str, fragment: &str) -> bool {
    fragment.split(['&', ';', '?']).any(|segment| {
        segment.split_once('=').is_some_and(|(key, value)| {
            let decoded = decode_query_component(key);
            let trimmed = decoded.trim();
            !value.is_empty()
                && is_property_key(trimmed)
                && is_sensitive_query_key_for_scheme(scheme, trimmed)
        })
    })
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

fn has_ambiguous_special_scheme_syntax(parsed: &Url, raw_url: &str) -> bool {
    let scheme = parsed.scheme();
    if !is_special_scheme(scheme) {
        return false;
    }
    let trimmed = raw_url.trim();
    if !(has_credential_delimiter(trimmed) || parsed.password().is_some()) {
        return false;
    }
    let before_query_or_frag = trimmed.split(['?', '#']).next().unwrap_or_default();
    if before_query_or_frag.contains('\\') {
        return true;
    }
    if is_special_authority_scheme(scheme) {
        let after_scheme = before_query_or_frag.get(scheme.len()..).unwrap_or_default();
        if !after_scheme.starts_with("://") || after_scheme.starts_with(":///") {
            return true;
        }
    }
    false
}

#[derive(Clone, Copy, Debug, Default)]
struct AuthorityColonInfo {
    has_colon: bool,
    empty_port: bool,
    path_has_at: bool,
}

fn is_valid_scheme(scheme: &str) -> bool {
    let bytes = scheme.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
}

fn raw_authority_colon_info(raw_url: &str) -> AuthorityColonInfo {
    let cleaned: Cow<'_, str> = if raw_url.bytes().any(|b| matches!(b, b'\t' | b'\r' | b'\n')) {
        Cow::Owned(
            raw_url
                .chars()
                .filter(|&c| !matches!(c, '\t' | '\r' | '\n'))
                .collect(),
        )
    } else {
        Cow::Borrowed(raw_url)
    };
    let mut current = cleaned.trim();
    let mut rest_opt = None;
    for _ in 0..=MAX_URL_NESTING_DEPTH {
        let Some((scheme, after_colon)) = current.split_once(':') else {
            break;
        };
        if !is_valid_scheme(scheme) {
            break;
        }
        if is_special_authority_scheme(scheme) {
            rest_opt = Some(after_colon.trim_start_matches(['/', '\\']));
            break;
        }
        if let Some(rest) = after_colon.strip_prefix("//") {
            rest_opt = Some(rest);
            break;
        }
        current = after_colon;
    }
    let Some(rest) = rest_opt else {
        return AuthorityColonInfo::default();
    };
    let authority_end = rest.find(['/', '\\', '?', '#']).unwrap_or(rest.len());
    let authority = rest.get(..authority_end).unwrap_or_default();
    let after_auth = rest.get(authority_end..).unwrap_or_default();
    let path_end = after_auth.find(['?', '#']).unwrap_or(after_auth.len());
    let path_has_at = after_auth
        .get(..path_end)
        .is_some_and(|path| path.contains('@'));

    let (userinfo, host_port) = match authority.rsplit_once('@') {
        Some((user, host)) => (Some(user), host),
        None => (None, authority),
    };
    let mut in_brackets = false;
    for (idx, byte) in host_port.bytes().enumerate() {
        match byte {
            b'[' => in_brackets = true,
            b']' => in_brackets = false,
            b':' if !in_brackets => {
                let after_colon = host_port.get(idx + 1..).unwrap_or_default();
                return AuthorityColonInfo {
                    has_colon: true,
                    empty_port: after_colon.is_empty(),
                    path_has_at,
                };
            }
            _ => {}
        }
    }
    if userinfo.is_some_and(|user| user.contains(':')) {
        return AuthorityColonInfo {
            has_colon: true,
            empty_port: false,
            path_has_at,
        };
    }
    AuthorityColonInfo {
        has_colon: false,
        empty_port: false,
        path_has_at,
    }
}

fn is_email_or_user_query_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "email"
            | "mail"
            | "user"
            | "username"
            | "uid"
            | "user_id"
            | "userid"
            | "login"
            | "account"
            | "principal"
            | "upn"
    )
}

fn segment_has_smuggled_authority_at(segment: &str, empty_port: bool) -> bool {
    let Some((before_at, after_at)) = segment.split_once('@') else {
        return false;
    };
    if empty_port {
        return true;
    }
    let Some((key, _value)) = before_at.split_once('=') else {
        return true;
    };
    after_at.contains(['/', ':']) || !is_email_or_user_query_key(key.trim())
}

fn query_has_smuggled_authority_at(query: &str, empty_port: bool) -> bool {
    query
        .split(['&', ';'])
        .any(|segment| segment_has_smuggled_authority_at(segment, empty_port))
}

fn semicolon_tail_has_smuggled_authority_at<'a>(
    tail: impl Iterator<Item = &'a str>,
    empty_port: bool,
) -> bool {
    tail.into_iter()
        .any(|segment| segment_has_smuggled_authority_at(segment, empty_port))
}

/// Returns `true` when `parsed` / `raw_url` contains ambiguous credential syntax.
///
/// Catches unencoded `#` or `?` characters that split credentials or sensitive parameters,
/// brace-quoted (`{...}`) or backslash-escaped (`\`) semicolon property syntax, ASCII control
/// characters alongside credential indicators, WHATWG special-scheme URLs with backslash
/// separators or non-canonical authority prefixes alongside credentials/properties,
/// semicolon-delimited properties in `username()` or malformed `host_str()`, as well as unencoded
/// `?`, `/`, `\`, or `;` characters inside passwords whose prefix parses as a host/port while
/// leaving `@` in the path, semicolon parameters, or query.
#[must_use]
pub fn has_ambiguous_url_credentials(parsed: &Url, raw_url: &str) -> bool {
    if raw_url.bytes().any(|b| b.is_ascii_control())
        && (has_credential_delimiter(raw_url) || parsed.password().is_some())
    {
        return true;
    }

    if has_ambiguous_special_scheme_syntax(parsed, raw_url) {
        return true;
    }

    let scheme = parsed.scheme();

    if !parsed.username().is_empty() {
        let decoded_user = percent_decode(parsed.username());
        if decoded_user.contains(';')
            || decoded_user.split_once('=').is_some_and(|(key, _)| {
                let trimmed = key.trim();
                is_property_key(trimmed) && is_sensitive_query_key_for_scheme(scheme, trimmed)
            })
        {
            return true;
        }
    }

    if let Some(host) = parsed.host_str()
        && host.contains(';')
    {
        let first = host.split(';').next().unwrap_or_default();
        if first.contains('=')
            || (parsed.port().is_some() && path_has_sensitive_semicolon_property(scheme, host))
        {
            return true;
        }
    }

    let (raw_authority, raw_path) = if parsed.cannot_be_a_base() {
        (None, "")
    } else {
        raw_hierarchical_authority_and_path(raw_url, parsed)
    };
    let raw_host = raw_authority.map(|auth| auth.rsplit_once('@').map_or(auth, |(_, host)| host));

    if !raw_path.is_empty()
        && path_has_dot_segment(raw_path, is_special_scheme(scheme))
        && path_has_sensitive_semicolon_property(scheme, raw_path)
    {
        return true;
    }

    if has_ambiguous_semicolon_credentials(parsed, raw_host, raw_path) {
        return true;
    }

    if let Some(fragment) = parsed.fragment()
        && (fragment.contains('@')
            || fragment_has_sensitive_key_value(scheme, fragment)
            || parsed
                .query_pairs()
                .any(|(k, _)| is_sensitive_query_key_for_scheme(scheme, k.trim()))
            || parsed
                .query()
                .is_some_and(|query| query_has_sensitive_semicolon_property(scheme, query))
            || path_has_sensitive_semicolon_property(scheme, parsed.path())
            || path_has_sensitive_semicolon_property(scheme, raw_path)
            || parsed
                .host_str()
                .is_some_and(|host| path_has_sensitive_semicolon_property(scheme, host)))
    {
        return true;
    }

    if !parsed.cannot_be_a_base() {
        let info = raw_authority_colon_info(raw_url);
        if info.has_colon {
            if parsed.path().contains('@') || raw_path.contains('@') {
                return true;
            }
            if let Some(query) = parsed.query()
                && query_has_smuggled_authority_at(query, info.empty_port)
            {
                return true;
            }
        }
    }

    if parsed.cannot_be_a_base() {
        let mut segments = parsed.path().split(';');
        let first = segments.next().unwrap_or_default();
        if first.contains("://") {
            let info = raw_authority_colon_info(first);
            if info.has_colon
                && (info.path_has_at
                    || semicolon_tail_has_smuggled_authority_at(segments, info.empty_port)
                    || parsed.query().is_some_and(|query| {
                        query_has_smuggled_authority_at(query, info.empty_port)
                    }))
            {
                return true;
            }
        }
    }

    false
}

fn decode_query_component(raw: &str) -> String {
    if raw.contains('+') {
        percent_decode(&raw.replace('+', " ")).into_owned()
    } else {
        percent_decode(raw).into_owned()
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
                percent_decode(key).into_owned()
            };
            let trimmed = decoded_key.trim();
            if is_property_key(trimmed)
                && is_sensitive_query_key_for_scheme(scheme, trimmed)
                && !value.is_empty()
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

fn has_semicolon_property_tail(part: &str) -> bool {
    part.split(';').skip(1).any(|segment| {
        segment.split_once('=').is_some_and(|(key, _)| {
            let decoded_key = decode_query_component(key);
            is_property_key(decoded_key.trim())
        })
    })
}

fn leading_query_key_is_sensitive(scheme: &str, part: &str) -> bool {
    part.split_once('=').is_some_and(|(raw_key, _)| {
        !raw_key.contains(';')
            && is_sensitive_query_key_for_scheme(scheme, decode_query_component(raw_key).trim())
    })
}

fn should_split_query_semicolons(scheme: &str, part: &str) -> bool {
    part.contains(';')
        && !leading_query_key_is_sensitive(scheme, part)
        && has_semicolon_property_tail(part)
}

fn redact_query_param(scheme: &str, part: &str) -> (String, bool) {
    if let Some((raw_key, raw_value)) = part.split_once('=') {
        let decoded_key = decode_query_component(raw_key);
        if is_sensitive_query_key_for_scheme(scheme, decoded_key.trim()) && !raw_value.is_empty() {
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
        if should_split_query_semicolons(scheme, part) {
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

fn redact_opaque_url(parsed: &Url, depth: usize) -> core::result::Result<Option<String>, ()> {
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
        redact_semicolon_tail(parsed.scheme(), &first_redacted, segments, false);
    let query_override = redact_query_pairs(parsed);

    if !first_modified && !tail_modified && query_override.is_none() {
        return Ok(None);
    }

    let mut result = format!("{}:{new_path}", parsed.scheme());
    if let Some(query) = query_override.as_deref().or_else(|| parsed.query()) {
        result.push('?');
        result.push_str(query);
    }
    if let Some(fragment) = parsed.fragment() {
        result.push('#');
        result.push_str(fragment);
    }
    Ok(Some(result))
}

fn redact_semicolon_component(scheme: &str, component: &str) -> Option<String> {
    if !component.contains(';') {
        return None;
    }
    let mut segments = component.split(';');
    let first = segments.next().unwrap_or_default();
    let (redacted, tail_modified) = redact_semicolon_tail(scheme, first, segments, false);
    tail_modified.then_some(redacted)
}

fn redact_hierarchical_url(parsed: &Url, trimmed: &str) -> Option<String> {
    let scheme = parsed.scheme();
    let has_password = parsed.password().is_some_and(|pw| !pw.is_empty());
    let (raw_authority, raw_path) = raw_hierarchical_authority_and_path(trimmed, parsed);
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
    let path_override = redact_semicolon_component(scheme, effective_path)
        .or_else(|| redact_semicolon_component(scheme, parsed.path()));
    let query_override = redact_query_pairs(parsed);

    if !has_password
        && host_override.is_none()
        && path_override.is_none()
        && query_override.is_none()
    {
        return None;
    }

    let has_authority = parsed
        .as_str()
        .get(parsed.scheme().len()..)
        .is_some_and(|rest| rest.starts_with("://"));
    let mut result = if has_authority {
        format!("{}://", parsed.scheme())
    } else {
        format!("{}:", parsed.scheme())
    };
    if has_authority {
        if !parsed.username().is_empty() || has_password {
            result.push_str(parsed.username());
            if has_password {
                result.push_str(":***");
            }
            result.push('@');
        }
        if let Some(host) = host_override.as_deref().or_else(|| parsed.host_str()) {
            result.push_str(host);
        }
        if let Some(port) = parsed.port() {
            result.push(':');
            result.push_str(&port.to_string());
        }
    }
    let path = path_override.as_deref().unwrap_or_else(|| parsed.path());
    if has_authority && !path.is_empty() && !path.starts_with('/') {
        result.push('/');
    }
    result.push_str(path);

    if let Some(query) = query_override.as_deref().or_else(|| parsed.query()) {
        result.push('?');
        result.push_str(query);
    }

    if let Some(fragment) = parsed.fragment() {
        result.push('#');
        result.push_str(fragment);
    }

    Some(result)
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

    if parsed.cannot_be_a_base() {
        return redact_opaque_url(&parsed, depth);
    }

    Ok(redact_hierarchical_url(&parsed, trimmed))
}

/// Returns a display/debug-safe copy of `raw_url` with embedded passwords and sensitive query
/// parameters replaced by `"***"`.
#[must_use]
pub fn redact_url(raw_url: &str) -> String {
    match redact_url_inner(raw_url, 0) {
        Ok(Some(redacted)) => redacted,
        Ok(None) => raw_url.to_string(),
        Err(()) => "<redacted-url>".to_string(),
    }
}

/// Extension methods for [`Url`] to extract local file paths.
pub trait UrlExtension {
    /// Get a file path from the URL.
    ///
    /// # Errors
    ///
    /// Returns an error if no file path is provided in the URL.
    fn to_file(&self) -> Result<PathBuf>;
}

impl UrlExtension for Url {
    fn to_file(&self) -> Result<PathBuf> {
        let url = self.as_str();
        let scheme = self.scheme();
        let end_index = url.find(['?', '#']).unwrap_or(url.len());
        let after_scheme = url.get(scheme.len() + 1..end_index).unwrap_or_default();
        let raw_path = if self.cannot_be_a_base() {
            after_scheme
        } else {
            after_scheme.strip_prefix("//").unwrap_or(after_scheme)
        };
        let decoded = percent_decode_str(raw_path).decode_utf8_lossy();
        let path = decoded.as_ref();

        if path == ":memory:" {
            return Err(Error::io("No file provided"));
        }

        if path.contains('\0') {
            return Err(Error::invalid_url("File path cannot contain NUL bytes"));
        }

        #[cfg(target_os = "windows")]
        let allow_unc = self
            .query_pairs()
            .any(|(k, v)| k == "allow_unc" && v.eq_ignore_ascii_case("true"));

        #[cfg(target_os = "windows")]
        let path: Cow<'_, str> = {
            let is_file_unc_host = self.scheme() == "file"
                && self
                    .host_str()
                    .is_some_and(|h| !h.is_empty() && !h.eq_ignore_ascii_case("localhost"));
            if is_file_unc_host && !allow_unc {
                return Err(Error::invalid_url(
                    "UNC/remote file URLs are blocked on Windows (pass allow_unc=true to opt in)",
                ));
            }
            let restored: Cow<'_, str> = if is_file_unc_host {
                Cow::Owned(format!("//{path}"))
            } else {
                Cow::Borrowed(path)
            };
            let starts_double_sep = restored.starts_with("//")
                || restored.starts_with("\\\\")
                || restored.starts_with("/\\")
                || restored.starts_with("\\/");
            if starts_double_sep {
                let normalized_prefix = restored.replace('/', "\\");
                if normalized_prefix.starts_with(r"\\?\")
                    || normalized_prefix.starts_with(r"\\.\")
                    || !allow_unc
                {
                    return Err(Error::invalid_url(
                        "UNC and device-namespace paths are blocked on Windows",
                    ));
                }
            }
            let bytes = restored.as_bytes();
            if bytes.len() >= 3
                && bytes.first() == Some(&b'/')
                && bytes.get(1).is_some_and(u8::is_ascii_alphabetic)
                && bytes.get(2) == Some(&b':')
            {
                // Strip preceding '/' only for Windows drive paths (e.g. /C:/foo or /C%3A/foo)
                match restored {
                    Cow::Borrowed(s) => Cow::Borrowed(s.strip_prefix('/').unwrap_or(s)),
                    Cow::Owned(s) => Cow::Owned(s.strip_prefix('/').unwrap_or(&s).to_string()),
                }
            } else {
                restored
            }
        };

        let path = path.replace('/', MAIN_SEPARATOR_STR);
        let file_path = PathBuf::from(path);

        #[cfg(target_os = "windows")]
        {
            use std::path::{Component, Prefix};
            for component in file_path.components() {
                match component {
                    Component::Prefix(prefix) => match prefix.kind() {
                        Prefix::Disk(_) => {}
                        Prefix::UNC(_, _) if allow_unc => {}
                        _ => {
                            return Err(Error::invalid_url(
                                "UNC and device-namespace paths are blocked on Windows",
                            ));
                        }
                    },
                    Component::Normal(part) => {
                        let part_str = part.to_string_lossy();
                        if crate::compression::is_windows_reserved_device_name(&part_str) {
                            return Err(Error::invalid_url(format!(
                                "Reserved Windows device name '{part_str}' is not allowed in file paths"
                            )));
                        }
                    }
                    _ => {}
                }
            }
        }

        let path = file_path.to_string_lossy().to_string();
        if path.is_empty() || path == MAIN_SEPARATOR_STR {
            return Err(Error::io("No file provided"));
        }
        Ok(file_path)
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use rsql_driver_test_utils::dataset_url;

    #[test]
    fn test_file() -> Result<()> {
        let dataset_file = dataset_url("file", "users.csv");
        let url = Url::parse(dataset_file.as_str())?;
        let path = url.to_file()?;
        assert!(path.exists());
        Ok(())
    }

    #[test]
    fn test_file_path() -> Result<()> {
        let url = Url::parse("file:///foo")?;
        let path = url.to_file()?.to_string_lossy().to_string();
        assert!(path.ends_with("foo"));
        Ok(())
    }

    #[test]
    fn test_file_percent_encoded_windows_drive_and_spaces() -> Result<()> {
        let url = Url::parse("json://C%3A/Users/test%20user/data.json?foo=bar")?;
        let path = url.to_file()?.to_string_lossy().to_string();
        #[cfg(target_os = "windows")]
        assert_eq!(path, r"C:\Users\test user\data.json");
        #[cfg(not(target_os = "windows"))]
        assert_eq!(path, "C:/Users/test user/data.json");

        let url_lower = Url::parse("csv://c%3a/Users/data.csv")?;
        let path_lower = url_lower.to_file()?.to_string_lossy().to_string();
        #[cfg(target_os = "windows")]
        assert_eq!(path_lower, r"c:\Users\data.csv");
        #[cfg(not(target_os = "windows"))]
        assert_eq!(path_lower, "c:/Users/data.csv");

        let url_leading_slash = Url::parse("parquet:///C%3A/tmp/test.parquet")?;
        let path_leading = url_leading_slash.to_file()?.to_string_lossy().to_string();
        #[cfg(target_os = "windows")]
        assert_eq!(path_leading, r"C:\tmp\test.parquet");
        #[cfg(not(target_os = "windows"))]
        assert_eq!(path_leading, "/C:/tmp/test.parquet");

        // file_path_to_url round-trips cleanly even for special `file://` scheme with spaces/#/%
        #[cfg(target_os = "windows")]
        let (sample_path, expected_roundtrip) = (
            r"C:\Users\me #1\100% data.json",
            r"C:\Users\me #1\100% data.json",
        );
        #[cfg(not(target_os = "windows"))]
        let (sample_path, expected_roundtrip) = (
            r"/tmp/me #1/100% data\slash.json",
            r"/tmp/me #1/100% data\slash.json",
        );
        let built = file_path_to_url("file", Path::new(sample_path), "a=1");
        let parsed = Url::parse(&built)?;
        let roundtrip = parsed.to_file()?.to_string_lossy().to_string();
        assert_eq!(roundtrip, expected_roundtrip);
        Ok(())
    }

    #[test]
    fn test_opaque_memory_and_scheme_path_to_file() -> Result<()> {
        for mem_url in [
            "sqlite::memory:",
            "rusqlite::memory:",
            "duckdb::memory:",
            "sqlite::memory:?cache=shared",
        ] {
            let parsed = Url::parse(mem_url)?;
            assert!(
                parsed.to_file().is_err(),
                "expected in-memory URL '{mem_url}' to return Err from to_file()"
            );
        }

        let opaque_csv = Url::parse("csv:users.csv")?;
        assert_eq!(opaque_csv.to_file()?, PathBuf::from("users.csv"));
        Ok(())
    }

    #[test]
    fn test_is_private_or_reserved_ip() {
        for private in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "ff02::1",
            "64:ff9b::169.254.169.254",
        ] {
            let ip: IpAddr = private.parse().unwrap();
            assert!(is_private_or_reserved_ip(ip), "expected private: {private}");
        }
        for public in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "2606:2800:220:1:248:1893:25c8:1946",
        ] {
            let ip: IpAddr = public.parse().unwrap();
            assert!(!is_private_or_reserved_ip(ip), "expected public: {public}");
        }
        assert!(resolve_and_validate_host_sync("localhost", 80, false).is_err());
        assert!(resolve_and_validate_host_sync("169.254.169.254", 80, false).is_err());
        assert!(resolve_and_validate_host_sync("127.0.0.1", 8080, true).is_ok());
    }

    #[test]
    fn test_file_error() -> Result<()> {
        let url = Url::parse("file://")?;
        assert!(url.to_file().is_err());
        Ok(())
    }

    #[test]
    fn test_percent_decode() {
        assert_eq!(percent_decode("p%40ss%2Fw%2Bord"), "p@ss/w+ord");
        assert_eq!(percent_decode("plain"), "plain");
    }

    #[test]
    fn test_validate_http_scheme() {
        assert_eq!(validate_http_scheme("http").unwrap(), "http");
        assert_eq!(validate_http_scheme("https").unwrap(), "https");
        assert!(validate_http_scheme("http://evil.com#").is_err());
        assert!(validate_http_scheme("ftp").is_err());
    }

    #[test]
    fn test_redact_url() {
        assert_eq!(
            redact_url("postgresql://user:supersecret@localhost:5432/app?sslmode=require"),
            "postgresql://user:***@localhost:5432/app?sslmode=require"
        );
        assert_eq!(
            redact_url(
                "athena://ak:sk@host/db?session_token=tok123&region=us-east-1&_headers=Authorization=Bearer%20xyz"
            ),
            "athena://ak:***@host/db?session_token=***&region=us-east-1&_headers=***"
        );
        assert_eq!(
            redact_url("snowflake://u@acct/db?private_key=PEMDATA&private_key_passphrase=pw"),
            "snowflake://u@acct/db?private_key=***&private_key_passphrase=***"
        );
        assert_eq!(redact_url("sqlite://app.db"), "sqlite://app.db");
        assert_eq!(redact_url("not a url with user:pw@host"), "<redacted-url>");
        assert_eq!(redact_url("not a url;PASSWORD=secret"), "<redacted-url>");
    }

    #[test]
    fn test_redact_opaque_jdbc_and_h2_urls() {
        assert_eq!(
            redact_url("jdbc:postgresql://user:secret@host:5432/db"),
            "jdbc:postgresql://user:***@host:5432/db"
        );
        assert_eq!(
            redact_url("jdbc:postgresql://host:5432/db?password=secret"),
            "jdbc:postgresql://host:5432/db?password=***"
        );
        assert_eq!(
            redact_url("jdbc:postgresql://user:secret1@host:5432/db?password=secret2&ssl=true"),
            "jdbc:postgresql://user:***@host:5432/db?password=***&ssl=true"
        );
        assert_eq!(
            redact_url("jdbc:h2:mem:test;USER=sa;PASSWORD=secret"),
            "jdbc:h2:mem:test;USER=sa;PASSWORD=***"
        );
        assert_eq!(
            redact_url("h2:mem:test;USER=sa;PASSWORD=secret"),
            "h2:mem:test;USER=sa;PASSWORD=***"
        );
        assert_eq!(
            redact_url("jdbc:sqlserver://host:1433;user=sa;password=secret"),
            "jdbc:sqlserver://host:1433;user=sa;password=***"
        );
        assert_eq!(
            redact_url("jdbc:h2:mem:test;DB_CLOSE_DELAY=-1"),
            "jdbc:h2:mem:test;DB_CLOSE_DELAY=-1"
        );
        assert_eq!(redact_url("jdbc:sqlite::memory:"), "jdbc:sqlite::memory:");
        assert_eq!(
            redact_url("h2://localhost/~/test;USER=sa;PASSWORD=secret"),
            "h2://localhost/~/test;USER=sa;PASSWORD=***"
        );
        // Unparseable or fragment-split credential-bearing URLs must never leak plaintext secrets
        for leaky in [
            "postgresql://user:pa#ss@host/db",
            "jdbc:postgresql://user:pa#ss@host/db",
            "postgresql://user:secret@bad host/db",
            "jdbc:postgresql://user:secret@bad host/db",
            "h2://mem:test;USER=sa;PASSWORD=secret",
            "postgres://user:1234?secret@host/db",
            "postgres://user:1234?a=pw@host",
            "postgres://user:1234/secret@host/db",
            "postgres://user:?secret@host/db",
            "postgres://user:?email=a@b.com",
            "jdbc:postgres://user:1234?secret@host/db",
            "jdbc:postgres://user:1234/secret@host/db",
            "jdbc:postgresql://user:1234;secret@host:5432/db",
            "jdbc:postgresql://user:;secret@host:5432/db",
            "jdbc:postgresql://user:1234;a=pw@host:5432/db",
            "postgresql://host/db?password=pa#ss",
            "postgresql://host/db?password=#ss",
            "h2:mem:test;PASSWORD=pa#ss",
            "jdbc:h2:mem:test;USER=sa;PASSWORD=pa#ss",
        ] {
            assert_eq!(redact_url(leaky), "<redacted-url>", "{leaky}");
        }
        // Legitimate URLs with emails in query params remain intact
        assert_eq!(
            redact_url("https://example.com:8443/users?email=a@b.com"),
            "https://example.com:8443/users?email=a@b.com"
        );
        assert_eq!(
            redact_url("sqlserver://myserver.database.windows.net:1433?uid=admin@myserver"),
            "sqlserver://myserver.database.windows.net:1433?uid=admin@myserver"
        );
        // Expanded sensitive query parameter keys are redacted
        for key in [
            "x-api-key",
            "api-key",
            "bearer",
            "jwt",
            "credential",
            "access_key",
            "sig",
            "signature",
            "X-Amz-Signature",
            "X-Goog-Signature",
            "sslkey",
        ] {
            let input = format!("https://example.com/data.csv?{key}=supersecret&other=1");
            let expected = format!("https://example.com/data.csv?{key}=***&other=1");
            assert_eq!(redact_url(&input), expected, "key {key}");
        }
        // Space-in-password URLs also never leak the plaintext password
        for spaced in [
            "postgresql://user:pa ss@host/db",
            "jdbc:postgresql://user:pa ss@host/db",
        ] {
            let redacted = redact_url(spaced);
            assert!(!redacted.contains("pa ss"), "{spaced} -> {redacted}");
            assert!(!redacted.contains("pa%20ss"), "{spaced} -> {redacted}");
        }
    }

    #[test]
    fn test_redact_opaque_query_fragment_and_extended_keys() {
        // Opaque URL with semicolon password after '?' must redact
        assert_eq!(
            redact_url("jdbc:h2:mem:test?x=1;PASSWORD=Secret"),
            "jdbc:h2:mem:test?x=1;PASSWORD=***"
        );
        // Fragment containing sensitive key=value must never leak
        assert_eq!(
            redact_url("https://host/data?a=1#access_token=SECRET"),
            "<redacted-url>"
        );
        // Oracle thin JDBC URLs without a port must never leak plaintext credentials
        for oracle_url in [
            "jdbc:oracle:thin:scott/tiger@myhost/orcl",
            "jdbc:oracle:thin:scott/tiger@//myhost/orcl",
            "jdbc:oracle:thin:scott/tiger@myhost:1521/orcl",
        ] {
            let redacted = redact_url(oracle_url);
            assert!(!redacted.contains("tiger"), "{oracle_url} -> {redacted}");
            assert_eq!(redacted, "<redacted-url>", "{oracle_url}");
        }
        // Whitespace/plus-padded query keys and percent-encoded semicolon property keys
        assert_eq!(
            redact_url("https://host/data?+auth=SECRET&%20bearer=TOK"),
            "https://host/data? auth=***& bearer=***"
        );
        assert_eq!(
            redact_url("jdbc:h2:mem:test;%70assword=SECRET"),
            "jdbc:h2:mem:test;%70assword=***"
        );
        // Additional sensitive key variants
        for key in [
            "passwd",
            "db_pwd",
            "ssl_pwd",
            "private_key_file_pwd",
            "keystorepass",
            "truststorepass",
            "sas",
            "sharedaccesskey",
            "accountkey",
            "account_key",
            "headers",
        ] {
            let input = format!("https://example.com/data.csv?{key}=supersecret&other=1");
            let expected = format!("https://example.com/data.csv?{key}=***&other=1");
            assert_eq!(redact_url(&input), expected, "key {key}");
        }
    }

    #[test]
    fn test_redact_host_semicolon_backslash_and_control_char_credentials() {
        // Non-special hierarchical URLs with semicolon properties in host_str()
        assert_eq!(
            redact_url("h2://mydb;USER=sa;PASSWORD=supersecret"),
            "h2://mydb;USER=sa;PASSWORD=***"
        );
        assert_eq!(
            redact_url("h2://localhost;USER=sa;PASSWORD=supersecret/db"),
            "h2://localhost;USER=sa;PASSWORD=***/db"
        );
        assert_eq!(
            redact_url("sqlserver://myserver;user=sa;password=supersecret"),
            "sqlserver://myserver;user=sa;password=***"
        );
        // Single-slash hierarchical URLs preserve single-colon prefix
        assert_eq!(
            redact_url("h2:/test;USER=sa;PASSWORD=supersecret"),
            "h2:/test;USER=sa;PASSWORD=***"
        );
        // Ambiguous host/username semicolon properties, backslash passwords, and control chars fail closed
        for leaky in [
            "h2://mydb;USER=sa;PASSWORD=p@ss",
            "sqlserver://host;user=sa;password=pa#ss",
            "h2://PASSWORD=supersecret;USER=sa",
            "h2://mydb;USER=sa;PASSWORD=p:1234",
            r"https://user:\MySecret@host/data.csv",
            r"https://user:1234\MySecret@host/data.csv",
            r"https:\\user:\MySecret@host/data.csv",
            r"https://host\dir;password=MYSECRET",
            "https:host/dir;password=MYSECRET",
            r"https:\\host/dir;password=MYSECRET",
            "https:///host/dir;password=MYSECRET",
            r"file://host\dir;password=MYSECRET",
            r"file:///C:\dir;password=MYSECRET",
            "https:\t//user:1234/MySecret@host/data.csv",
            "https:/\n/user:secret@host/data.csv",
            "https://user:\rMySecret@host/data.csv",
        ] {
            let redacted = redact_url(leaky);
            assert_eq!(redacted, "<redacted-url>", "{leaky}");
            assert!(!redacted.contains("MySecret"), "{leaky}");
            assert!(!redacted.contains("MYSECRET"), "{leaky}");
            assert!(!redacted.contains("supersecret"), "{leaky}");
            assert!(!redacted.contains("p@ss"), "{leaky}");
        }
        // Canonical special-scheme path semicolon properties still redact cleanly
        assert_eq!(
            redact_url("https://host/dir;password=MYSECRET"),
            "https://host/dir;password=***"
        );
    }

    #[test]
    fn test_redact_dotted_property_keys_and_semicolon_query_pairs() {
        // Dotted semicolon property keys and fragment keys
        assert_eq!(
            redact_url("jdbc:h2:mem:test;ssl.keystore.password=TopSecret123"),
            "jdbc:h2:mem:test;ssl.keystore.password=***"
        );
        assert_eq!(
            redact_url("jdbc:h2:mem:test;auth.token=TopSecret123;ssl.pwd=OtherSecret"),
            "jdbc:h2:mem:test;auth.token=***;ssl.pwd=***"
        );
        assert_eq!(
            redact_url("https://host/data#ssl.password=TopSecret123"),
            "<redacted-url>"
        );
        assert!(!is_property_key("."));
        assert!(!is_property_key(".."));
        assert!(is_property_key("ssl.keystore.password"));

        // Sensitive leading query keys (`password`, `cookie`, `_headers`, `Proxy-Authorization`)
        // must NOT be split on `;` because RFC 3986 / `Url::query_pairs()` splits only on `&`.
        assert_eq!(
            redact_url("sqlserver://host:1433/db?password=MySecret;encrypt=true"),
            "sqlserver://host:1433/db?password=***"
        );
        assert_eq!(
            redact_url("postgresql://host:5432/db?password=my;k=secretpart"),
            "postgresql://host:5432/db?password=***"
        );
        assert_eq!(
            redact_url("https://example.com/data.csv?cookie=sid=SECRET1;csrf=SECRET2"),
            "https://example.com/data.csv?cookie=***"
        );
        assert_eq!(
            redact_url("https://example.com/data.csv?_headers=Cookie=sid=SECRET1;csrf=SECRET2"),
            "https://example.com/data.csv?_headers=***"
        );
        assert_eq!(
            redact_url(
                "https://example.com/data.csv?_headers=Authorization=Bearer%20tok;Proxy-Authorization=Basic%20SECRET"
            ),
            "https://example.com/data.csv?_headers=***"
        );
        assert_eq!(
            redact_url(
                "https://example.com/data.csv?_headers=Authorization=Bearer%20s1;X-Api-Key=k2"
            ),
            "https://example.com/data.csv?_headers=***"
        );
        assert_eq!(
            redact_url("https://example.com/data.csv?Proxy-Authorization=Basic%20SECRET"),
            "https://example.com/data.csv?Proxy-Authorization=***"
        );
        assert_eq!(
            redact_url("https://example.com/data.csv?proxy_authorization=Basic%20SECRET"),
            "https://example.com/data.csv?proxy_authorization=***"
        );
        // Non-sensitive leading query keys still split semicolon tails to redact trailing secrets
        assert_eq!(
            redact_url("jdbc:postgresql://host:5432/db?a=1;password=secret"),
            "jdbc:postgresql://host:5432/db?a=1;password=***"
        );
        assert_eq!(
            redact_url("jdbc:postgresql://host:5432/db?mode=rw;token=secret"),
            "jdbc:postgresql://host:5432/db?mode=rw;token=***"
        );
        assert_eq!(
            redact_url("jdbc:postgresql://host:5432/db?a=1;password=Secret1;token=Secret2"),
            "jdbc:postgresql://host:5432/db?a=1;password=***;token=***"
        );
        // Raw password containing a literal ';' without a trailing property is redacted in full
        assert_eq!(
            redact_url("https://host/data?password=my;pass"),
            "https://host/data?password=***"
        );
    }

    #[test]
    fn test_redact_multi_prefix_opaque_and_at_authority_smuggling() {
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
            let redacted = redact_url(leaky);
            assert_eq!(redacted, "<redacted-url>", "{leaky}");
            assert!(!redacted.contains("MySecret"), "{leaky}");
        }

        // Legitimate URLs with credentials, ports, and email query params continue to work
        assert_eq!(
            redact_url("postgresql://user:pass@host:5432/db?email=a@b.com"),
            "postgresql://user:***@host:5432/db?email=a@b.com"
        );
        assert_eq!(
            redact_url("postgresql://user:pass@host/db?email=a@b.com"),
            "postgresql://user:***@host/db?email=a@b.com"
        );
        assert_eq!(
            redact_url("jdbc:h2:tcp://user:secret@host:9092/db"),
            "jdbc:h2:tcp://user:***@host:9092/db"
        );
    }

    #[test]
    fn test_ipv6_special_purpose_and_transition_ranges_blocked() {
        for blocked in [
            "::ffff:0:127.0.0.1",
            "::ffff:0:1.1.1.1",
            "2002:7f00:0001::1",
            "2002:c0a8:0101::1",
            "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
            "2001:0002::1",
            "2001:0020::1",
            "fec0::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(
                is_private_or_reserved_ip(ip),
                "expected special-purpose IPv6 blocked: {blocked}"
            );
        }
    }

    #[test]
    fn test_redact_dot_segment_path_normalization_secrets() -> Result<()> {
        for leaky in [
            "h2://localhost/x;USER=sa;PASSWORD=MySecret/../db",
            "h2://localhost/a;PASSWORD=MySecret/..",
            "https://host/a;token=MySecret/../b",
            "h2://localhost/a;PASSWORD=pa/..#ss",
            "h2:/x;USER=sa;PASSWORD=MySecret/../db",
            "h2://localhost/x;USER=sa;PASSWORD=MySecret/%2e%2e/db",
            "postgres://user:1234/MySecret@host/../db",
        ] {
            let parsed = Url::parse(leaky)?;
            assert!(
                has_ambiguous_url_credentials(&parsed, leaky),
                "expected ambiguous credentials for {leaky}"
            );
            let redacted = redact_url(leaky);
            assert_eq!(redacted, "<redacted-url>", "{leaky}");
            assert!(!redacted.contains("MySecret"), "{leaky}");
            assert!(!redacted.contains("pa"), "{leaky}");
        }
        Ok(())
    }

    #[test]
    fn test_to_file_rejects_nul_and_windows_unc_or_devices() -> Result<()> {
        let nul_url = Url::parse("file:///tmp/a%00b.csv")?;
        assert!(nul_url.to_file().is_err());

        #[cfg(target_os = "windows")]
        {
            for bad in [
                "file://attacker/share/a.csv",
                "file:///%5C%5Cattacker%5Cshare%5Ca.csv",
                "csv:////attacker/share/a.csv",
                "csv://%5C%5Cattacker%5Cshare%5Ca.csv",
                "csv:////./pipe/foo",
                "csv:////?/C:/foo.csv",
                "file:///%5C%5C.%5Cpipe%5Cfoo",
                "file:///CON",
                "file:///AUX.csv",
                "csv:///tmp/COM1.csv",
                "csv:///tmp/COM%C2%B9.csv",
            ] {
                let parsed = Url::parse(bad)?;
                let res = parsed.to_file();
                assert!(
                    res.is_err(),
                    "expected Windows URL to be rejected: {bad} (parsed='{}', host={:?}, path='{}', got={res:?})",
                    parsed.as_str(),
                    parsed.host_str(),
                    parsed.path()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn test_redact_plus_padded_semicolon_query_and_fragment_credentials() -> Result<()> {
        for leaky in [
            "https://host/db?a=1;+password=pa#ss",
            "jdbc:h2:mem:test?a=1;+password=pa#ss",
            "https://host/db?a=1;+password=#ss",
            "https://host/data#+access_token=SECRET",
            "https://host/data#a=1&+access_token=SECRET",
            "https://host/data#a=1;+password=SECRET",
        ] {
            let parsed = Url::parse(leaky)?;
            assert!(
                has_ambiguous_url_credentials(&parsed, leaky),
                "expected ambiguous credentials for {leaky}"
            );
            let redacted = redact_url(leaky);
            assert_eq!(redacted, "<redacted-url>", "{leaky}");
            assert!(!redacted.contains("SECRET"), "{leaky}");
            assert!(!redacted.contains("ss"), "{leaky}");
        }
        Ok(())
    }

    #[test]
    fn test_file_path_keys_and_fwf_headers_not_misclassified() {
        for path_key in [
            "private_key_file",
            "credentials_file",
            "ssl_key_path",
            "password_file",
            "ssl.keystore.path",
        ] {
            assert!(
                !is_sensitive_query_key(path_key),
                "file-path key must not be classified as inline secret: {path_key}"
            );
        }
        for inline_secret_key in [
            "private_key",
            "private_key_pem",
            "private_key_passphrase",
            "private_key_file_pwd",
            "key_file_password",
            "credentials",
        ] {
            assert!(
                is_sensitive_query_key(inline_secret_key),
                "inline secret key must remain sensitive: {inline_secret_key}"
            );
        }

        let fwf_url = "fwf:///tmp/data.fwf?widths=5,10&headers=id,name";
        assert_eq!(redact_url(fwf_url), fwf_url);
        let snowflake_file_url = "snowflake://alice@acct.snowflakecomputing.com/db?private_key_file=/path/key.p8&public_key_file=/path/key.pub";
        assert_eq!(redact_url(snowflake_file_url), snowflake_file_url);
        let bq_file_url = "bigquery://project?credentials_file=/path/sa.json";
        assert_eq!(redact_url(bq_file_url), bq_file_url);
    }

    #[test]
    fn test_redact_question_mark_split_semicolon_credentials() {
        for leaky in [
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
        ] {
            let redacted = redact_url(leaky);
            assert_eq!(redacted, "<redacted-url>", "{leaky}");
            assert!(!redacted.contains("Secret"), "{leaky}");
        }

        // Non-sensitive final semicolon segments before '?' remain unaffected
        assert_eq!(
            redact_url("h2:mem:test;DB_CLOSE_DELAY=-1?dependency=1"),
            "h2:mem:test;DB_CLOSE_DELAY=-1?dependency=1"
        );
        assert_eq!(
            redact_url("jdbc:sqlserver://host:1433;user=sa;password=secret;encrypt=true?foo=bar"),
            "jdbc:sqlserver://host:1433;user=sa;password=***;encrypt=true?foo=bar"
        );
        assert_eq!(
            redact_url("h2://localhost;USER=sa;PASSWORD=secret/db?foo=bar"),
            "h2://localhost;USER=sa;PASSWORD=***/db?foo=bar"
        );
    }

    #[test]
    fn test_redact_brace_quoted_and_backslash_escaped_semicolon_credentials() {
        for leaky in [
            "jdbc:sqlserver://host:1433;user=sa;password={My;Secret};databaseName=app",
            "sqlserver://host:1433/db;user=sa;password={My;Secret}",
            "sqlserver://host;user=sa;password={My;Secret}",
            "jdbc:sqlserver://host:1433;user=sa;password=%7BMy;Secret%7D",
            "jdbc:sqlserver://host:1433;user=sa;password={My;k=Secret}",
            "jdbc:sqlserver://host:1433;user=sa;password={My}};Secret};databaseName=app",
            "jdbc:sqlserver://host:1433/db?a=1;password={My;Secret}",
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
            r"jdbc:h2:mem:test?a=1;\PASSWORD=SuperSecret",
            r"jdbc:h2:mem:test?a=1;PASSWORD=My\;Secret",
        ] {
            let redacted = redact_url(leaky);
            assert_eq!(redacted, "<redacted-url>", "{leaky}");
            assert!(!redacted.contains("Secret"), "{leaky}");
            assert!(!redacted.contains("SuperSecret"), "{leaky}");
        }

        // Valid Windows paths and non-sensitive backslash values remain unaffected
        assert_eq!(
            redact_url(r"jdbc:h2:file:C:\Users\me\test;USER=sa;PASSWORD=secret"),
            r"jdbc:h2:file:C:\Users\me\test;USER=sa;PASSWORD=***"
        );
        assert_eq!(
            redact_url(r"h2:file:C:\Users\me\test;DB_CLOSE_DELAY=-1"),
            r"h2:file:C:\Users\me\test;DB_CLOSE_DELAY=-1"
        );
        assert_eq!(
            redact_url(
                r"jdbc:h2:mem:test;USER=sa;PASSWORD=secret;INIT=RUNSCRIPT FROM 'C:\init.sql'"
            ),
            r"jdbc:h2:mem:test;USER=sa;PASSWORD=***;INIT=RUNSCRIPT FROM 'C:\init.sql'"
        );
    }
}
