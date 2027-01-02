use crate::SnowflakeError;
use crate::results::{
    ColumnDefinition, PartitionFetcher, SnowflakeAuth, SnowflakeQueryResult, encode_path_segment,
    parse_http_error, take_data_rows,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use file_type::FileType;
use jiff::civil::{Date, DateTime};
use jiff::tz::Offset;
use jiff::{Timestamp, ToSpan};
use jwt_simple::prelude::{Claims, Duration, RS256KeyPair, RS256PublicKey, RSAKeyPairLike};
use reqwest::StatusCode;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
#[cfg(target_os = "windows")]
use rsql_driver::is_windows_reserved_device_name;
use rsql_driver::{
    ColumnInfo, Error, Metadata, Result, ResultSchema, TypedConnection, TypedDriver, ValueRef,
    open_regular_file, percent_decode, redact_url,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlparser::dialect::{Dialect, SnowflakeDialect};
use std::collections::HashMap;
use std::fmt::{self, Write};
use std::future::{Future, ready};
use std::io::Read;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration as StdDuration, Instant};
use url::Url;

const DEFAULT_STATEMENT_TIMEOUT_SECS: u64 = 60;
const CONNECT_TIMEOUT: StdDuration = StdDuration::from_secs(30);
const REQUEST_TIMEOUT: StdDuration = StdDuration::from_secs(300);
const INITIAL_POLL_BACKOFF: StdDuration = StdDuration::from_millis(200);
const MAX_POLL_BACKOFF: StdDuration = StdDuration::from_secs(2);
const DEFAULT_POLL_TIMEOUT: StdDuration = StdDuration::from_secs(300);
const JWT_REFRESH_MARGIN_MINUTES: i64 = 5;
const MAX_KEY_FILE_BYTES: u64 = 1024 * 1024;
const EPOCH_DATE: Date = Date::constant(1970, 1, 1);
const EPOCH_DATETIME: DateTime = DateTime::constant(1970, 1, 1, 0, 0, 0, 0);

const DATE_FORMATS: (&str, &str) = ("YYYY-MM-DD", "%Y-%m-%d");
const TIME_FORMATS: (&str, &str) = ("HH24:MI:SS.FF", "%H:%M:%S.%f");
const DATETIME_NO_TZ_FORMATS: (&str, &str) = ("YYYY-MM-DDTHH24:MI:SS.FF", "%Y-%m-%dT%H:%M:%S.%f");
const DATETIME_TZ_FORMATS: (&str, &str) =
    ("YYYY-MM-DDTHH24:MI:SS.FFTZHTZM", "%Y-%m-%dT%H:%M:%S.%f%:z");

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = SnowflakeConnection;

    fn identifier(&self) -> &'static str {
        "snowflake"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        let password = parsed_url
            .password()
            .map(|raw| percent_decode(raw).into_owned());
        SnowflakeConnection::new(url, password).await
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

pub(crate) struct KeyPairAuth {
    issuer: String,
    subject: String,
    key_pair: RS256KeyPair,
    cached: Mutex<(String, DateTime)>,
}

impl KeyPairAuth {
    fn new(issuer: String, subject: String, key_pair: RS256KeyPair) -> Result<Self> {
        let (token, expires_at) = Self::sign_token(&issuer, &subject, &key_pair)?;
        Ok(Self {
            issuer,
            subject,
            key_pair,
            cached: Mutex::new((token, expires_at)),
        })
    }

    fn sign_token(
        issuer: &str,
        subject: &str,
        key_pair: &RS256KeyPair,
    ) -> Result<(String, DateTime)> {
        let claims = Claims::create(Duration::from_hours(1))
            .with_issuer(issuer)
            .with_subject(subject);
        #[expect(
            clippy::map_err_ignore,
            reason = "SnowflakeError maps JWT signing failures to a unit variant"
        )]
        let token = key_pair
            .sign(claims)
            .map_err(|_| SnowflakeError::JwtSignature)
            .map_err(Error::io_from)?;
        let expires_at = Offset::UTC
            .to_datetime(Timestamp::now())
            .checked_add(1.hour())?;
        Ok((token, expires_at))
    }

    pub(crate) fn current_token(&self) -> Result<String> {
        let mut guard = self
            .cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let threshold = Offset::UTC
            .to_datetime(Timestamp::now())
            .checked_add(JWT_REFRESH_MARGIN_MINUTES.minutes())?;
        if guard.1 <= threshold {
            let (token, expires_at) =
                Self::sign_token(&self.issuer, &self.subject, &self.key_pair)?;
            *guard = (token.clone(), expires_at);
            return Ok(token);
        }
        Ok(guard.0.clone())
    }

    #[cfg(test)]
    fn expires_at(&self) -> DateTime {
        self.cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1
    }

    #[cfg(test)]
    fn set_expires_at(&self, dt: DateTime) {
        self.cached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .1 = dt;
    }
}

pub struct SnowflakeConnection {
    url: String,
    base_url: String,
    auth: Arc<SnowflakeAuth>,
    statement_timeout_secs: u64,
    poll_timeout: StdDuration,
    request_timeout: StdDuration,
    client: reqwest::Client,
}

impl fmt::Debug for SnowflakeConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SnowflakeConnection")
            .field("url", &redact_url(&self.url))
            .field("base_url", &self.base_url)
            .field("auth", &self.auth)
            .finish_non_exhaustive()
    }
}

struct StatementCancelGuard {
    client: reqwest::Client,
    auth: Arc<SnowflakeAuth>,
    base_url: String,
    handle: Option<String>,
}

impl Drop for StatementCancelGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take()
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let client = self.client.clone();
            let auth = Arc::clone(&self.auth);
            let base_url = self.base_url.clone();
            rt.spawn(async move {
                cancel_statement_best_effort(&client, &auth, &base_url, &handle).await;
            });
        }
    }
}

async fn cancel_statement_best_effort(
    client: &reqwest::Client,
    auth: &SnowflakeAuth,
    base_url: &str,
    handle: &str,
) {
    let encoded_handle = encode_path_segment(handle);
    let url = format!("{base_url}/{encoded_handle}/cancel");
    if let Ok(req) = auth.apply_headers(client.post(&url)) {
        drop(req.send().await);
    }
}

#[cfg(all(feature = "tls-rustls-ring", not(target_family = "wasm")))]
#[expect(
    deprecated,
    reason = "tls-rustls-ring explicitly selects the ring crypto provider"
)]
pub(crate) fn install_rustls_ring_provider() {
    let _install_result = rustls::crypto::ring::default_provider().install_default();
}

#[cfg(test)]
pub(crate) fn test_http_client() -> reqwest::Client {
    #[cfg(all(feature = "tls-rustls-ring", not(target_family = "wasm")))]
    install_rustls_ring_provider();
    reqwest::Client::new()
}

#[cfg(not(any(
    feature = "tls-native-tls",
    feature = "tls-rustls-aws-lc-rs",
    feature = "tls-rustls-ring"
)))]
fn ensure_tls_for_url(url: &str) -> Result<()> {
    if url.starts_with("https://") {
        return Err(Error::connection(
            "TLS required for Snowflake HTTPS endpoint, but rsql_driver_snowflake was compiled without a TLS feature; enable tls-native-tls, tls-rustls-aws-lc-rs, or tls-rustls-ring",
        ));
    }
    Ok(())
}

#[cfg(any(
    feature = "tls-native-tls",
    feature = "tls-rustls-aws-lc-rs",
    feature = "tls-rustls-ring"
))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches no-TLS fail-closed helper signature"
)]
const fn ensure_tls_for_url(_url: &str) -> Result<()> {
    Ok(())
}

fn parse_timeout_params(
    query_params: &HashMap<String, String>,
) -> Result<(u64, StdDuration, StdDuration)> {
    let (statement_timeout_secs, poll_timeout) = match query_params.get("timeout") {
        Some(raw) => {
            let secs = raw.parse::<u64>().map_err(|error| {
                Error::invalid_url(format!("invalid Snowflake timeout {raw}: {error}"))
            })?;
            let poll = if secs > 0 {
                StdDuration::from_secs(secs)
            } else {
                DEFAULT_POLL_TIMEOUT
            };
            (secs, poll)
        }
        None => (DEFAULT_STATEMENT_TIMEOUT_SECS, DEFAULT_POLL_TIMEOUT),
    };
    let request_timeout = poll_timeout.clamp(StdDuration::from_secs(1), REQUEST_TIMEOUT);
    Ok((statement_timeout_secs, poll_timeout, request_timeout))
}

fn validate_key_file_path(path: &Path, param_name: &str) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(Error::invalid_url(format!(
            "Snowflake {param_name} must not be empty"
        )));
    }
    let raw = path.to_string_lossy();
    if raw.contains('\0') {
        return Err(Error::invalid_url(format!(
            "Snowflake {param_name} path cannot contain NUL bytes"
        )));
    }

    #[cfg(target_os = "windows")]
    {
        use std::path::{Component, Prefix};
        let starts_double_sep = raw.starts_with("//")
            || raw.starts_with("\\\\")
            || raw.starts_with("/\\")
            || raw.starts_with("\\/");
        if starts_double_sep {
            return Err(Error::invalid_url(format!(
                "Snowflake {param_name} cannot use UNC or device-namespace paths on Windows"
            )));
        }
        for component in path.components() {
            match component {
                Component::Prefix(prefix) => match prefix.kind() {
                    Prefix::Disk(_) => {}
                    _ => {
                        return Err(Error::invalid_url(format!(
                            "Snowflake {param_name} cannot use UNC or device-namespace paths on Windows"
                        )));
                    }
                },
                Component::Normal(part) => {
                    let part_str = part.to_string_lossy();
                    if is_windows_reserved_device_name(&part_str) {
                        return Err(Error::invalid_url(format!(
                            "Snowflake {param_name} cannot use reserved Windows device name '{part_str}'"
                        )));
                    }
                }
                _ => {}
            }
        }
    }

    Ok(())
}

fn read_key_file_sync(path: &Path, param_name: &str) -> Result<String> {
    validate_key_file_path(path, param_name)?;
    let file = open_regular_file(path).map_err(|error| {
        Error::io(format!(
            "failed to read Snowflake {param_name} {}: {error}",
            path.display()
        ))
    })?;
    let meta = file.metadata().map_err(|error| {
        Error::io(format!(
            "failed to inspect Snowflake {param_name} {}: {error}",
            path.display()
        ))
    })?;
    if meta.len() > MAX_KEY_FILE_BYTES {
        return Err(Error::io(format!(
            "Snowflake {param_name} {} exceeds maximum allowed size of {MAX_KEY_FILE_BYTES} bytes",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_KEY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            Error::io(format!(
                "failed to read Snowflake {param_name} {}: {error}",
                path.display()
            ))
        })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_KEY_FILE_BYTES {
        return Err(Error::io(format!(
            "Snowflake {param_name} {} exceeds maximum allowed size of {MAX_KEY_FILE_BYTES} bytes",
            path.display()
        )));
    }
    String::from_utf8(bytes).map_err(|error| {
        Error::io(format!(
            "Snowflake {param_name} {} is not valid UTF-8: {error}",
            path.display()
        ))
    })
}

async fn read_key_file_bounded(path: &Path, param_name: &'static str) -> Result<String> {
    validate_key_file_path(path, param_name)?;
    let path_owned = path.to_path_buf();
    tokio::task::spawn_blocking(move || read_key_file_sync(&path_owned, param_name))
        .await
        .map_err(|error| Error::io(format!("Snowflake {param_name} read task failed: {error}")))?
}

impl SnowflakeConnection {
    /// Establish a new connection to Snowflake.
    ///
    /// # Errors
    /// Errors if the URL is malformed, the account, user, private key, or public key are missing,
    /// or if the private key or public key files are missing or malformed.
    pub(crate) async fn new(url: &str, password: Option<String>) -> Result<Self> {
        let parsed_url = Url::parse(url)?;
        if parsed_url.scheme() != "snowflake" {
            return Err(Error::invalid_url(format!(
                "expected snowflake URL scheme, found {}",
                parsed_url.scheme()
            )));
        }
        let query_params: HashMap<String, String> = parsed_url.query_pairs().into_owned().collect();
        let host = parsed_url
            .host_str()
            .ok_or(SnowflakeError::MissingAccount)
            .map_err(|error| Error::io(error.to_string()))?
            .to_string();
        let account = host
            .split('.')
            .next()
            .ok_or(SnowflakeError::MissingAccount)
            .map_err(|error| Error::io(error.to_string()))?;
        let user = if parsed_url.username().is_empty() {
            query_params.get("user").cloned().unwrap_or_default()
        } else {
            percent_decode(parsed_url.username()).into_owned()
        };
        let (statement_timeout_secs, poll_timeout, request_timeout) =
            parse_timeout_params(&query_params)?;
        let base_url = match parsed_url.port() {
            Some(port) => format!("https://{host}:{port}/api/v2/statements"),
            None => format!("https://{host}/api/v2/statements"),
        };
        ensure_tls_for_url(&base_url)?;

        let auth = if let Some(password) = password {
            #[expect(
                clippy::map_err_ignore,
                reason = "SnowflakeError maps header conversion failures to a unit variant"
            )]
            let _validated = HeaderValue::from_str(&format!("Bearer {password}"))
                .map_err(|_| SnowflakeError::MalformedHeaders)
                .map_err(|error| Error::io(error.to_string()))?;
            Arc::new(SnowflakeAuth::OAuth(password))
        } else {
            let private_key_file = query_params
                .get("private_key_file")
                .ok_or(SnowflakeError::MissingPrivateKey)
                .map_err(|error| Error::io(error.to_string()))?;
            let public_key_file = query_params
                .get("public_key_file")
                .ok_or(SnowflakeError::MissingPublicKey)
                .map_err(|error| Error::io(error.to_string()))?;

            let private_key_path = Path::new(private_key_file);
            let public_key_path = Path::new(public_key_file);
            validate_key_file_path(private_key_path, "private_key_file")?;
            validate_key_file_path(public_key_path, "public_key_file")?;

            let private_key = read_key_file_bounded(private_key_path, "private_key_file").await?;
            let public_key = read_key_file_bounded(public_key_path, "public_key_file").await?;
            #[expect(
                clippy::map_err_ignore,
                reason = "SnowflakeError maps key parsing failures to unit variants"
            )]
            let key_pair = RS256KeyPair::from_pem(&private_key)
                .map_err(|_| SnowflakeError::MalformedPrivateKey)
                .map_err(|error| Error::io(error.to_string()))?;

            let (issuer, subject) = get_issuer_and_subject(&public_key, account, &user)?;
            let kp = KeyPairAuth::new(issuer, subject, key_pair)?;
            Arc::new(SnowflakeAuth::KeyPair(Arc::new(kp)))
        };

        let client = Self::new_http_client(request_timeout)?;
        Ok(Self {
            url: url.to_string(),
            base_url,
            auth,
            statement_timeout_secs,
            poll_timeout,
            request_timeout,
            client,
        })
    }

    fn new_http_client(request_timeout: StdDuration) -> Result<reqwest::Client> {
        let mut header_map = HeaderMap::new();
        header_map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        let version = env!("CARGO_PKG_VERSION");
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        let user_agent = format!("rsql/{version} ({os}; {arch})");

        #[cfg(all(feature = "tls-rustls-ring", not(target_family = "wasm")))]
        install_rustls_ring_provider();

        #[expect(
            clippy::map_err_ignore,
            reason = "SnowflakeError maps HTTP client build failures to a unit variant"
        )]
        reqwest::ClientBuilder::new()
            .user_agent(user_agent)
            .default_headers(header_map)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(CONNECT_TIMEOUT.min(request_timeout))
            .timeout(request_timeout)
            .build()
            .map_err(|_| SnowflakeError::ClientCreation)
            .map_err(|error| Error::io(error.to_string()))
    }

    async fn request_with_bindings(
        &self,
        sql: &str,
        bindings: Option<serde_json::Value>,
    ) -> Result<reqwest::Response> {
        ensure_tls_for_url(&self.base_url)?;
        let mut body = serde_json::Map::from_iter([
            ("statement".to_string(), json!(sql)),
            ("timeout".to_string(), json!(self.statement_timeout_secs)),
            (
                "parameters".to_string(),
                json!({
                    "DATE_OUTPUT_FORMAT": DATE_FORMATS.0,
                    "TIME_OUTPUT_FORMAT": TIME_FORMATS.0,
                    "TIMESTAMP_LTZ_OUTPUT_FORMAT": DATETIME_NO_TZ_FORMATS.0,
                    "TIMESTAMP_NTZ_OUTPUT_FORMAT": DATETIME_NO_TZ_FORMATS.0,
                    "TIMESTAMP_OUTPUT_FORMAT": DATETIME_NO_TZ_FORMATS.0,
                    "TIMESTAMP_TZ_OUTPUT_FORMAT": DATETIME_TZ_FORMATS.0,
                }),
            ),
        ]);
        if let Some(bindings) = bindings {
            body.insert("bindings".to_string(), bindings);
        }
        let req = self
            .auth
            .apply_headers(self.client.post(&self.base_url))?
            .body(serde_json::Value::Object(body).to_string());
        req.send()
            .await
            .map_err(|error| SnowflakeError::Request(error.without_url()))
            .map_err(Error::io_from)
    }

    fn resolve_status_url(&self, status_url: &str) -> Result<Url> {
        let base =
            Url::parse(&self.base_url).map_err(|error| Error::invalid_url(error.to_string()))?;
        let resolved = base
            .join(status_url)
            .map_err(|error| Error::io(format!("invalid Snowflake statementStatusUrl: {error}")))?;
        if resolved.origin() != base.origin() {
            return Err(Error::io(format!(
                "refusing Snowflake statementStatusUrl with mismatched origin: {status_url}"
            )));
        }
        Ok(resolved)
    }

    async fn cancel_and_timeout(&self, cancel_guard: &mut StatementCancelGuard) -> Error {
        if let Some(handle) = cancel_guard.handle.take() {
            cancel_statement_best_effort(&self.client, &self.auth, &self.base_url, &handle).await;
        }
        Error::cancelled("Snowflake statement polling timed out")
    }

    async fn execute_and_poll(
        &self,
        sql: &str,
        bindings: Option<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        let started = Instant::now();
        let mut response = self.request_with_bindings(sql, bindings).await?;
        let mut backoff = INITIAL_POLL_BACKOFF;
        let mut cancel_guard = StatementCancelGuard {
            client: self.client.clone(),
            auth: Arc::clone(&self.auth),
            base_url: self.base_url.clone(),
            handle: None,
        };

        loop {
            let status = response.status();
            if !status.is_success() {
                cancel_guard.handle = None;
                return Err(parse_http_error(status, response).await);
            }

            let body: serde_json::Value =
                crate::results::read_bounded_json(response, "Response").await?;

            if status != StatusCode::ACCEPTED {
                cancel_guard.handle = None;
                return Ok(body);
            }

            if let Some(handle) = body
                .get("statementHandle")
                .and_then(serde_json::Value::as_str)
            {
                cancel_guard.handle = Some(handle.to_string());
            }

            let elapsed = started.elapsed();
            if elapsed >= self.poll_timeout {
                return Err(self.cancel_and_timeout(&mut cancel_guard).await);
            }

            let status_path = body
                .get("statementStatusUrl")
                .and_then(serde_json::Value::as_str)
                .map(ToString::to_string)
                .or_else(|| {
                    body.get("statementHandle")
                        .and_then(serde_json::Value::as_str)
                        .map(|handle| format!("/api/v2/statements/{}", encode_path_segment(handle)))
                })
                .ok_or_else(|| {
                    Error::io(
                        SnowflakeError::ResponseContent(
                            "HTTP 202 response missing statementStatusUrl and statementHandle"
                                .into(),
                        )
                        .to_string(),
                    )
                })?;
            let poll_url = self.resolve_status_url(&status_path)?;

            let remaining = self.poll_timeout.saturating_sub(elapsed);
            tokio::time::sleep(backoff.min(remaining)).await;
            backoff = (backoff * 2).min(MAX_POLL_BACKOFF);

            let remaining_after_sleep = self.poll_timeout.saturating_sub(started.elapsed());
            if remaining_after_sleep.is_zero() {
                return Err(self.cancel_and_timeout(&mut cancel_guard).await);
            }

            ensure_tls_for_url(poll_url.as_str())?;
            let poll_request = self.auth.apply_headers(
                self.client
                    .get(poll_url.as_str())
                    .timeout(remaining_after_sleep.min(self.request_timeout)),
            )?;
            response = match poll_request.send().await {
                Ok(resp) => resp,
                Err(error) if error.is_timeout() && started.elapsed() >= self.poll_timeout => {
                    return Err(self.cancel_and_timeout(&mut cancel_guard).await);
                }
                Err(error) => {
                    return Err(Error::io(
                        SnowflakeError::Request(error.without_url()).to_string(),
                    ));
                }
            };
        }
    }

    #[cfg(test)]
    fn set_base_url(&mut self, base_url: &str) {
        self.base_url = format!("{base_url}/api/v2/statements");
    }
}

/// Generate a fingerprint for a public key
/// Doing this manually since `jwt_simple` uses url-safe base64 when standard is required.
///
/// # Errors
/// Errors if the public key is malformed.
fn public_key_fingerprint(public_key: &str) -> Result<String> {
    #[expect(
        clippy::map_err_ignore,
        reason = "SnowflakeError maps public key parsing failures to a unit variant"
    )]
    let public_key = RS256PublicKey::from_pem(public_key)
        .map_err(|_| SnowflakeError::MalformedPublicKey)
        .map_err(Error::io_from)?;
    #[expect(
        clippy::map_err_ignore,
        reason = "SnowflakeError maps public key encoding failures to a unit variant"
    )]
    let pub_key_der = public_key
        .to_der()
        .map_err(|_| SnowflakeError::MalformedPublicKey)
        .map_err(Error::io_from)?;
    let mut hasher = Sha256::new();
    hasher.update(&pub_key_der);
    Ok(STANDARD.encode(hasher.finalize()))
}

/// Get issuer and subject for a public key
/// Snowflake requires the issuer and subject to be constructed with the account, user, and fingerprint.
///
/// # Errors
/// Errors if the public key is malformed.
fn get_issuer_and_subject(public_key: &str, account: &str, user: &str) -> Result<(String, String)> {
    let fingerprint = public_key_fingerprint(public_key)?;
    let account = account.to_ascii_uppercase();
    let user = user.to_ascii_uppercase();
    let issuer = format!("{account}.{user}.SHA256:{fingerprint}");
    let subject = format!("{account}.{user}");
    Ok((issuer, subject))
}

fn extract_affected_rows(response_json: &serde_json::Value) -> u64 {
    if let Some(stats) = response_json
        .get("stats")
        .and_then(serde_json::Value::as_object)
    {
        let mut total: u64 = 0;
        let mut found = false;
        for key in [
            "numRowsInserted",
            "numRowsUpdated",
            "numRowsDeleted",
            "numDuplicateRowsUpdated",
        ] {
            if let Some(val) = stats.get(key).and_then(serde_json::Value::as_u64) {
                total = total.saturating_add(val);
                found = true;
            }
        }
        if found {
            return total;
        }
    }

    response_json
        .get("data")
        .and_then(serde_json::Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(serde_json::Value::as_array)
        .and_then(|row| row.first())
        .and_then(serde_json::Value::as_str)
        .and_then(|val| val.parse::<u64>().ok())
        .unwrap_or(0)
}

impl TypedConnection for SnowflakeConnection {
    type QueryResult<'c> = SnowflakeQueryResult;

    fn url(&self) -> &str {
        &self.url
    }

    async fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        'c: 'p,
    {
        let bindings = to_snowflake_bindings(params);
        let response_json = self.execute_and_poll(sql, bindings).await?;
        Ok(extract_affected_rows(&response_json))
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let bindings = to_snowflake_bindings(params);
        let mut response_json = self.execute_and_poll(sql, bindings).await?;

        let handle = response_json
            .get("statementHandle")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| SnowflakeError::ResponseContent("No handle in Response".into()))
            .map_err(Error::io_from)?
            .to_string();
        let result_set_metadata = response_json
            .get("resultSetMetaData")
            .ok_or_else(|| {
                SnowflakeError::ResponseContent("No result-set metadata in response".into())
            })
            .map_err(Error::io_from)?;
        let partition_info = result_set_metadata
            .get("partitionInfo")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| SnowflakeError::ResponseContent("No partition data in response".into()))
            .map_err(Error::io_from)?;
        if partition_info.len() > crate::results::MAX_PARTITIONS {
            return Err(Error::io(format!(
                "Snowflake result partition count ({}) exceeds maximum allowed limit ({})",
                partition_info.len(),
                crate::results::MAX_PARTITIONS
            )));
        }
        for (idx, info) in partition_info.iter().enumerate() {
            if let Some(uncompressed) = info
                .get("uncompressedSize")
                .and_then(serde_json::Value::as_u64)
                && !usize::try_from(uncompressed)
                    .is_ok_and(|n| n <= crate::results::MAX_RESPONSE_BODY_BYTES)
            {
                return Err(Error::io(format!(
                    "Snowflake partition {idx} uncompressedSize ({uncompressed} bytes) exceeds maximum allowed size ({} bytes)",
                    crate::results::MAX_RESPONSE_BODY_BYTES
                )));
            }
        }
        let partition_count = partition_info.len();
        let column_definitions: Vec<_> = result_set_metadata
            .get("rowType")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                SnowflakeError::ResponseContent("No ResultSet row type info in response".into())
            })
            .map_err(Error::io_from)?
            .iter()
            .map(ColumnDefinition::try_from_value)
            .collect::<Result<Vec<_>>>()?;

        let schema = ResultSchema::new(
            column_definitions
                .iter()
                .map(|col| {
                    ColumnInfo::with_type(col.name(), col.data_type(), col.native_type(), None)
                })
                .collect(),
        );

        let initial_rows = take_data_rows(&mut response_json)?;
        let fetcher = (partition_count > 1).then(|| {
            PartitionFetcher::new(
                self.client.clone(),
                Arc::clone(&self.auth),
                self.base_url.clone(),
                handle,
                partition_count,
            )
        });

        Ok(SnowflakeQueryResult::new(
            schema,
            column_definitions,
            initial_rows,
            fetcher,
        ))
    }

    fn metadata(&mut self) -> impl Future<Output = Result<Arc<Metadata>>> + Send {
        ready(Ok(Arc::new(Metadata::with_dialect(self.dialect()))))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(SnowflakeDialect {})
    }
}

fn to_snowflake_bindings(values: &[ValueRef<'_>]) -> Option<serde_json::Value> {
    if values.is_empty() {
        return None;
    }
    let mut bindings = serde_json::Map::with_capacity(values.len());
    for (i, value) in values.iter().enumerate() {
        let (sf_type, sf_value) = match value {
            ValueRef::Null => ("TEXT", serde_json::Value::Null),
            ValueRef::Bool(v) => ("BOOLEAN", json!(v.to_string())),
            ValueRef::I8(v) => ("FIXED", json!(v.to_string())),
            ValueRef::I16(v) => ("FIXED", json!(v.to_string())),
            ValueRef::I32(v) => ("FIXED", json!(v.to_string())),
            ValueRef::I64(v) => ("FIXED", json!(v.to_string())),
            ValueRef::I128(v) => ("FIXED", json!(v.to_string())),
            ValueRef::U8(v) => ("FIXED", json!(v.to_string())),
            ValueRef::U16(v) => ("FIXED", json!(v.to_string())),
            ValueRef::U32(v) => ("FIXED", json!(v.to_string())),
            ValueRef::U64(v) => ("FIXED", json!(v.to_string())),
            ValueRef::U128(v) => ("FIXED", json!(v.to_string())),
            ValueRef::F32(v) => ("REAL", json!(v.to_string())),
            ValueRef::F64(v) => ("REAL", json!(v.to_string())),
            ValueRef::Str(v) | ValueRef::Json(v) => {
                ("TEXT", serde_json::Value::String((*v).to_string()))
            }
            ValueRef::Bytes(v) => {
                let mut hex_str = String::with_capacity(v.len() * 2);
                for byte in *v {
                    write!(&mut hex_str, "{byte:02x}").unwrap_or_default();
                }
                ("BINARY", serde_json::Value::String(hex_str))
            }
            ValueRef::Decimal(v) => ("FIXED", json!(v.to_string())),
            ValueRef::Date(v) => {
                let millis = v.duration_since(EPOCH_DATE).as_millis();
                ("DATE", json!(millis.to_string()))
            }
            ValueRef::Time(v) => {
                let nanos: i64 = i64::from(v.hour()) * 3_600_000_000_000
                    + i64::from(v.minute()) * 60_000_000_000
                    + i64::from(v.second()) * 1_000_000_000
                    + i64::from(v.subsec_nanosecond());
                ("TIME", json!(nanos.to_string()))
            }
            ValueRef::DateTime(v) => {
                let nanos = v.duration_since(EPOCH_DATETIME).as_nanos();
                ("TIMESTAMP_NTZ", json!(nanos.to_string()))
            }
            ValueRef::Timestamp(v) => {
                ("TIMESTAMP_TZ", json!(format!("{} 1440", v.as_nanosecond())))
            }
            _ => ("TEXT", json!(value.to_string())),
        };
        let binding = json!({"type": sf_type, "value": sf_value});
        bindings.insert((i + 1).to_string(), binding);
    }
    Some(serde_json::Value::Object(bindings))
}

#[cfg(test)]
mod test {
    use super::*;
    use jiff::civil;
    use jiff::civil::Time;
    use rsql_driver::{QueryResultExt, Row, TypedConnectionExt, Value};
    use serde_json::json;
    use std::str::FromStr;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[expect(
        clippy::too_many_lines,
        reason = "mock Snowflake API response JSON fixture"
    )]
    fn initial_response_json() -> serde_json::Value {
        json!({
            "resultSetMetaData": {
                "numRows": 2,
                "format": "jsonv2",
                "partitionInfo": [
                    {
                        "rowCount": 1,
                        "uncompressedSize": 133
                    },
                    {
                        "rowCount": 1,
                        "uncompressedSize": 133
                    }
                ],
                "rowType": [
                    {
                        "name": "Int",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": false,
                        "type": "fixed",
                        "byteLength": null,
                        "length": null,
                        "scale": 0,
                        "precision": 1,
                        "collation": null
                    },
                    {
                        "name": "Float",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": false,
                        "type": "fixed",
                        "byteLength": null,
                        "length": null,
                        "scale": 1,
                        "precision": 2,
                        "collation": null
                    },
                    {
                        "name": "Boolean",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": true,
                        "type": "boolean",
                        "byteLength": null,
                        "length": null,
                        "scale": null,
                        "precision": null,
                        "collation": null
                    },
                    {
                        "name": "Time",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": true,
                        "type": "time",
                        "byteLength": null,
                        "length": null,
                        "scale": 9,
                        "precision": 0,
                        "collation": null
                    },
                    {
                        "name": "Date",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": true,
                        "type": "date",
                        "byteLength": null,
                        "length": null,
                        "scale": null,
                        "precision": null,
                        "collation": null
                    },
                    {
                        "name": "DateTimeNTZ",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": true,
                        "type": "timestamp_ntz",
                        "byteLength": null,
                        "length": null,
                        "scale": 9,
                        "precision": 0,
                        "collation": null
                    },
                    {
                        "name": "DateTimeTZ",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": true,
                        "type": "timestamp_tz",
                        "byteLength": null,
                        "length": null,
                        "scale": 9,
                        "precision": 0,
                        "collation": null
                    }
                ]
            },
            "data": [
                [
                    "1",
                    "2.1",
                    "false",
                    "19:57:48.000000000",
                    "2024-08-14",
                    "2024-08-14T19:57:48.000000000",
                    "2024-08-14T19:57:48.000000000-0700"
                ],
            ],
            "code": "090001",
            "statementStatusUrl": "/api/v2/statements/01b69c52-0002-cff6-007b-7807000435b2?requestId=d6b5ab52-ffdb-41ec-84f1-33709b075eaf",
            "requestId": "d6b5ab52-ffdb-41ec-84f1-33709b075eaf",
            "sqlState": "00000",
            "statementHandle": "01b69c52-0002-cff6-007b-7807000435b2",
            "message": "Statement executed successfully.",
            "createdOn": 123_456
        })
    }

    fn partition_handle_response_json() -> serde_json::Value {
        json!({
            "data": [
                [
                    "2",
                    "3.1",
                    "true",
                    "23:59:59.123456789",
                    "2000-01-01",
                    "2000-01-01T23:59:59.123456789",
                    "2000-01-01T23:59:59.123456789-0000"
                ]
            ]
        })
    }

    #[tokio::test]
    async fn test_query_against_mock() -> Result<()> {
        let mock = MockServer::start().await;
        let response_json = initial_response_json();
        let handle = "01b69c52-0002-cff6-007b-7807000435b2";
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response_json))
            .mount(&mock)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/api/v2/statements/{handle}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(partition_handle_response_json()),
            )
            .expect(1)
            .mount(&mock)
            .await;

        let database_url = "snowflake://abc123.snowflakecomputing.com/?user=test".to_string();
        let mut connection =
            SnowflakeConnection::new(&database_url, Some("auth_token".to_string())).await?;
        assert_eq!(database_url, connection.url());
        connection.set_base_url(&mock.uri());

        let bytes = vec![0x00u8, 0xab, 0xff];
        let mut result = connection
            .query(
                "SELECT Int, Float, Boolean, Time, Date, DateTimeNTZ, DateTimeTZ, FROM table LIMIT 2",
                (&bytes,),
            )
            .await?;
        let row1 = result.next().await?.map(Row::to_owned_values).transpose()?;
        assert_eq!(
            row1,
            Some(vec![
                Value::I64(1),
                Value::Decimal(rust_decimal::Decimal::new(21, 1)),
                Value::Bool(false),
                Value::Time(Time::new(19, 57, 48, 0)?),
                Value::Date(Date::new(2024, 8, 14)?),
                Value::DateTime(DateTime::from_parts(
                    Date::new(2024, 8, 14)?,
                    Time::new(19, 57, 48, 0)?,
                )),
                Value::Timestamp(Timestamp::from_str("2024-08-15T02:57:48Z")?),
            ])
        );
        let row2 = result.next().await?.map(Row::to_owned_values).transpose()?;
        assert_eq!(
            row2,
            Some(vec![
                Value::I64(2),
                Value::Decimal(rust_decimal::Decimal::new(31, 1)),
                Value::Bool(true),
                Value::Time(Time::new(23, 59, 59, 123_456_789)?),
                Value::Date(Date::new(2000, 1, 1)?),
                Value::DateTime(DateTime::from_parts(
                    Date::new(2000, 1, 1)?,
                    Time::new(23, 59, 59, 123_456_789)?
                )),
                Value::Timestamp(Timestamp::from_str("2000-01-01T23:59:59.123456789Z")?),
            ])
        );
        assert!(result.next().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_lazy_partition_not_fetched_until_needed() -> Result<()> {
        let mock = MockServer::start().await;
        let handle = "01b69c52-0002-cff6-007b-7807000435b2";
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(initial_response_json()))
            .mount(&mock)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/api/v2/statements/{handle}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(partition_handle_response_json()),
            )
            .expect(0)
            .mount(&mock)
            .await;

        let database_url = "snowflake://abc123.snowflakecomputing.com/?user=test";
        let mut connection =
            SnowflakeConnection::new(database_url, Some("auth_token".to_string())).await?;
        connection.set_base_url(&mock.uri());

        let mut result = connection.query("SELECT * FROM table", ()).await?;
        let row1 = result.next().await?;
        assert!(row1.is_some());
        drop(result);
        Ok(())
    }

    #[test]
    fn test_jwt_refresh_updates_expiry() {
        let keypair = RS256KeyPair::generate(2048).expect("generate keypair");
        let public_cert = keypair.public_key().to_pem().expect("export public pem");
        let (issuer, subject) =
            get_issuer_and_subject(&public_cert, "abc123", "test").expect("issuer and subject");
        let kp_auth = KeyPairAuth::new(issuer, subject, keypair).expect("keypair auth");
        let nearly_expired = Offset::UTC
            .to_datetime(Timestamp::now())
            .checked_add(2.minutes())
            .expect("near expiry");
        kp_auth.set_expires_at(nearly_expired);

        let _token = kp_auth.current_token().expect("refresh jwt");
        let refreshed = kp_auth.expires_at();
        let threshold = Offset::UTC
            .to_datetime(Timestamp::now())
            .checked_add(30.minutes())
            .expect("threshold");
        assert!(refreshed > threshold);
    }

    #[tokio::test]
    async fn test_execute_against_mock() -> Result<()> {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [["3"]]})))
            .mount(&mock)
            .await;

        let database_url = "snowflake://abc123.snowflakecomputing.com/?user=test";
        let mut connection =
            SnowflakeConnection::new(database_url, Some("auth_token".to_string())).await?;
        connection.set_base_url(&mock.uri());

        assert_eq!(connection.execute("DELETE FROM table", ()).await?, 3);
        Ok(())
    }

    #[tokio::test]
    async fn test_query_missing_metadata() -> Result<()> {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statementHandle": "handle",
                "data": []
            })))
            .mount(&mock)
            .await;

        let database_url = "snowflake://abc123.snowflakecomputing.com/?user=test";
        let mut connection =
            SnowflakeConnection::new(database_url, Some("auth_token".to_string())).await?;
        connection.set_base_url(&mock.uri());

        assert!(connection.query("SELECT 1", ()).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_private_key_paths_are_parsed_before_loading() {
        let result = SnowflakeConnection::new(
            "snowflake://abc123.snowflakecomputing.com/?user=test&private_key_file=missing-private.pem&public_key_file=missing-public.pem",
            None,
        )
        .await;
        assert!(result.is_err());
    }

    #[test]
    fn test_get_issuer_and_subject() {
        let keypair = RS256KeyPair::generate(2048).expect("cannot generate key for tests");
        let public_cert = keypair
            .public_key()
            .to_pem()
            .expect("cannot generate cert for tests");
        let expected_thumbprint =
            public_key_fingerprint(&public_cert).expect("cannot generate thumbprint");
        let (issuer, subject) = get_issuer_and_subject(&public_cert, "abc123", "test")
            .expect("Failed to get issuer and subject");
        assert_eq!(subject, "ABC123.TEST");
        assert_eq!(issuer, format!("ABC123.TEST.SHA256:{expected_thumbprint}"));
    }

    #[test]
    fn test_column_maps_null() {
        let column = ColumnDefinition::new("column".to_string(), "fixed".to_string(), None);
        assert_eq!(
            column.convert_to_value(&json!(null)).ok(),
            Some(Value::Null)
        );
    }

    #[test]
    fn test_float_column() {
        let column = ColumnDefinition::new("decimal".to_string(), "fixed".to_string(), Some(5));
        assert_eq!(
            column
                .convert_to_value(&json!("1.23456"))
                .expect("failed to convert to value"),
            Value::Decimal(rust_decimal::Decimal::new(123_456, 5))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("0.00001"))
                .expect("failed to convert to value"),
            Value::Decimal(rust_decimal::Decimal::new(1, 5))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("-123.45678"))
                .expect("failed to convert to value"),
            Value::Decimal(rust_decimal::Decimal::new(-12_345_678, 5))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("9999999.99999"))
                .expect("failed to convert to value"),
            Value::Decimal(rust_decimal::Decimal::new(999_999_999_999, 5))
        );
        assert!(column.convert_to_value(&json!("not_a_number")).is_err());
        assert!(column.convert_to_value(&json!("1,23456")).is_err());

        let real_column = ColumnDefinition::new("real".to_string(), "real".to_string(), None);
        assert_eq!(
            real_column.convert_to_value(&json!("1.25")).expect("real"),
            Value::F64(1.25)
        );
    }

    #[test]
    fn test_int_column() {
        let int_column = ColumnDefinition::new("int".to_string(), "fixed".to_string(), None);

        assert_eq!(
            int_column
                .convert_to_value(&json!("1"))
                .expect("failed to convert to _value"),
            Value::I64(1)
        );
        assert_eq!(
            int_column
                .convert_to_value(&json!("0"))
                .expect("failed to convert to _value"),
            Value::I64(0)
        );
        assert_eq!(
            int_column
                .convert_to_value(&json!("156516516514"))
                .expect("invalid value"),
            Value::I64(156_516_516_514)
        );
        assert_eq!(
            int_column
                .convert_to_value(&json!("-9999999"))
                .expect("failed to convert to value"),
            Value::I64(-9_999_999)
        );
        assert_eq!(
            int_column
                .convert_to_value(&json!(i64::MIN.to_string()))
                .expect("failed to convert to value"),
            Value::I64(i64::MIN)
        );
        assert_eq!(
            int_column
                .convert_to_value(&json!(i64::MAX.to_string()))
                .expect("failed to convert to value"),
            Value::I64(i64::MAX)
        );
        assert!(int_column.convert_to_value(&json!("1.3434")).is_err());
    }

    #[test]
    fn test_boolean_column() {
        let column = ColumnDefinition::new("bool".to_string(), "boolean".to_string(), None);
        assert_eq!(
            column
                .convert_to_value(&json!("true"))
                .expect("failed to convert to value"),
            Value::Bool(true)
        );
        assert_eq!(
            column
                .convert_to_value(&json!("false"))
                .expect("failed to convert to value"),
            Value::Bool(false)
        );
        assert!(column.convert_to_value(&json!("not_a_boolean")).is_err());
    }

    #[test]
    fn test_date_column() {
        let column = ColumnDefinition::new("date".to_string(), "date".to_string(), None);
        assert_eq!(
            column
                .convert_to_value(&json!("2024-08-24"))
                .expect("failed to convert to value"),
            Value::Date(civil::date(2024, 8, 24))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("1993-05-07"))
                .expect("failed to convert to value"),
            Value::Date(civil::date(1993, 5, 7))
        );
        assert!(column.convert_to_value(&json!("not_a_date")).is_err());
    }

    #[test]
    fn test_time_column() {
        let column = ColumnDefinition::new("time".to_string(), "time".to_string(), None);
        assert_eq!(
            column
                .convert_to_value(&json!("12:00:00.000000000"))
                .expect("failed to convert to value"),
            Value::Time(civil::time(12, 0, 0, 0))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("00:00:00.123456789"))
                .expect("failed to convert to value"),
            Value::Time(civil::time(0, 0, 0, 123_456_789))
        );
        assert!(column.convert_to_value(&json!("not_a_time")).is_err());
    }

    #[test]
    fn test_datetime_ntz_column() {
        let column = ColumnDefinition::new(
            "timestamp_ntz".to_string(),
            "timestamp_ntz".to_string(),
            None,
        );
        assert_eq!(
            column
                .convert_to_value(&json!("2025-01-01T23:59:59.000000000"))
                .expect("failed to convert to value"),
            Value::DateTime(DateTime::from_parts(
                civil::date(2025, 1, 1),
                civil::time(23, 59, 59, 0),
            ))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("2001-01-01T23:59:59.123456789"))
                .expect("failed to convert to value"),
            Value::DateTime(DateTime::from_parts(
                civil::date(2001, 1, 1),
                civil::time(23, 59, 59, 123_456_789),
            ))
        );
        assert!(column.convert_to_value(&json!("not_a_datetime")).is_err());
    }

    #[test]
    fn test_datetime_ltz_column() {
        let column = ColumnDefinition::new(
            "timestamp_ltz".to_string(),
            "timestamp_ltz".to_string(),
            None,
        );
        assert_eq!(
            column
                .convert_to_value(&json!("2025-01-01T23:59:59.000000000"))
                .expect("failed to convert to value"),
            Value::DateTime(DateTime::from_parts(
                civil::date(2025, 1, 1),
                civil::time(23, 59, 59, 0),
            ))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("2001-01-01T23:59:59.123456789"))
                .expect("failed to convert to value"),
            Value::DateTime(DateTime::from_parts(
                civil::date(2001, 1, 1),
                civil::time(23, 59, 59, 123_456_789),
            ))
        );
        assert!(column.convert_to_value(&json!("not_a_datetime")).is_err());
    }

    #[test]
    fn test_datetime_tz_column() {
        let column =
            ColumnDefinition::new("timestamp_tz".to_string(), "timestamp_tz".to_string(), None);
        assert_eq!(
            column
                .convert_to_value(&json!("2025-01-01T23:59:59.000000000-0700"))
                .expect("failed to convert to value"),
            Value::Timestamp(Timestamp::from_str("2025-01-02T06:59:59Z").expect("valid timestamp"))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("2001-01-01T23:59:59.123456789+0000"))
                .expect("failed to convert to value"),
            Value::Timestamp(
                Timestamp::from_str("2001-01-01T23:59:59.123456789Z").expect("valid timestamp")
            )
        );
        assert_eq!(
            column
                .convert_to_value(&json!("2025-03-15T09:08:07.123Z"))
                .expect("failed to convert to value"),
            Value::Timestamp(
                Timestamp::from_str("2025-03-15T09:08:07.123Z").expect("valid timestamp")
            )
        );
        assert!(column.convert_to_value(&json!("not_a_datetime")).is_err());
    }

    #[test]
    fn test_to_snowflake_bindings_empty() {
        let result = to_snowflake_bindings(&[]);
        assert!(result.is_none());
    }

    #[test]
    fn test_to_snowflake_bindings_with_values() {
        let bytes = [0x00u8, 0xab, 0xff];
        let values = [
            ValueRef::I32(42),
            ValueRef::Str("hello"),
            ValueRef::Null,
            ValueRef::F64(1.5),
            ValueRef::Bool(true),
            ValueRef::Bytes(&bytes),
        ];
        let result = to_snowflake_bindings(&values).expect("bindings object");
        assert_eq!(result["1"]["type"], "FIXED");
        assert_eq!(result["1"]["value"], "42");
        assert_eq!(result["2"]["type"], "TEXT");
        assert_eq!(result["2"]["value"], "hello");
        assert_eq!(result["3"]["type"], "TEXT");
        assert!(result["3"]["value"].is_null());
        assert_eq!(result["4"]["type"], "REAL");
        assert_eq!(result["4"]["value"], "1.5");
        assert_eq!(result["5"]["type"], "BOOLEAN");
        assert_eq!(result["5"]["value"], "true");
        assert_eq!(result["6"]["type"], "BINARY");
        assert_eq!(result["6"]["value"], "00abff");
    }

    #[test]
    fn test_to_snowflake_bindings_all_remaining_variants() {
        let arr_items = [Value::I32(1)];
        let values = [
            ValueRef::I8(-1),
            ValueRef::I16(-2),
            ValueRef::I64(-4),
            ValueRef::I128(-5),
            ValueRef::U8(1),
            ValueRef::U16(2),
            ValueRef::U32(3),
            ValueRef::U64(4),
            ValueRef::U128(5),
            ValueRef::F32(1.25),
            ValueRef::Decimal(rust_decimal::Decimal::new(123, 2)),
            ValueRef::Date(Date::constant(2024, 5, 6)),
            ValueRef::Time(Time::constant(12, 34, 56, 0)),
            ValueRef::DateTime(DateTime::constant(2024, 5, 6, 12, 34, 56, 0)),
            ValueRef::Array(&arr_items),
        ];
        let result = to_snowflake_bindings(&values).expect("bindings object");
        assert_eq!(result["1"]["type"], "FIXED");
        assert_eq!(result["2"]["type"], "FIXED");
        assert_eq!(result["3"]["type"], "FIXED");
        assert_eq!(result["4"]["type"], "FIXED");
        assert_eq!(result["5"]["type"], "FIXED");
        assert_eq!(result["6"]["type"], "FIXED");
        assert_eq!(result["7"]["type"], "FIXED");
        assert_eq!(result["8"]["type"], "FIXED");
        assert_eq!(result["9"]["type"], "FIXED");
        assert_eq!(result["10"]["type"], "REAL");
        assert_eq!(result["11"]["type"], "FIXED");
        assert_eq!(result["12"]["type"], "DATE");
        assert_eq!(result["12"]["value"], "1714953600000");
        assert_eq!(result["13"]["type"], "TIME");
        assert_eq!(result["13"]["value"], "45296000000000");
        assert_eq!(result["14"]["type"], "TIMESTAMP_NTZ");
        assert_eq!(result["14"]["value"], "1714998896000000000");
        assert_eq!(result["15"]["type"], "TEXT");

        let ts_val = Timestamp::from_second(1_714_998_896).expect("ts");
        let ts_bindings = to_snowflake_bindings(&[ValueRef::Timestamp(ts_val)]).expect("ts");
        assert_eq!(ts_bindings["1"]["type"], "TIMESTAMP_TZ");
        assert_eq!(ts_bindings["1"]["value"], "1714998896000000000 1440");
    }

    #[test]
    fn test_to_snowflake_bindings_extreme_dates_and_datetimes() {
        let values = [
            ValueRef::Date(Date::constant(9999, 12, 31)),
            ValueRef::Date(Date::constant(-9999, 1, 1)),
            ValueRef::Date(Date::constant(1969, 12, 31)),
            ValueRef::DateTime(DateTime::constant(9999, 12, 31, 23, 59, 59, 999_999_999)),
            ValueRef::DateTime(DateTime::constant(-9999, 1, 1, 0, 0, 0, 0)),
            ValueRef::DateTime(DateTime::constant(1969, 12, 31, 23, 59, 59, 999_999_999)),
        ];
        let result = to_snowflake_bindings(&values).expect("bindings object");

        assert_eq!(result["1"]["type"], "DATE");
        assert_eq!(result["1"]["value"], "253402214400000");

        assert_eq!(result["2"]["type"], "DATE");
        assert_eq!(result["2"]["value"], "-377705116800000");

        assert_eq!(result["3"]["type"], "DATE");
        assert_eq!(result["3"]["value"], "-86400000");

        assert_eq!(result["4"]["type"], "TIMESTAMP_NTZ");
        assert_eq!(result["4"]["value"], "253402300799999999999");

        assert_eq!(result["5"]["type"], "TIMESTAMP_NTZ");
        assert_eq!(result["5"]["value"], "-377705116800000000000");

        assert_eq!(result["6"]["type"], "TIMESTAMP_NTZ");
        assert_eq!(result["6"]["value"], "-1");
    }

    #[tokio::test]
    async fn test_driver_trait_metadata_dialect_and_url_errors() -> Result<()> {
        use rsql_driver::Driver as DynDriver;

        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "snowflake");
        assert_eq!(DynDriver::identifier(&driver), "snowflake");
        assert!(format!("{driver:?}").contains("Driver"));

        let file_type = FileType::from_bytes(b"plain");
        assert!(!TypedDriver::supports_file_type(&driver, file_type));
        assert!(!DynDriver::supports_file_type(&driver, file_type));

        assert!(TypedDriver::connect(&driver, "://invalid").await.is_err());
        assert!(
            SnowflakeConnection::new(
                "http://acct.snowflakecomputing.com/",
                Some("tok".to_string())
            )
            .await
            .is_err()
        );
        assert!(
            SnowflakeConnection::new("snowflake:///no-host", Some("tok".to_string()))
                .await
                .is_err()
        );
        assert!(
            SnowflakeConnection::new("snowflake://acct.snowflakecomputing.com/", None)
                .await
                .is_err()
        );
        assert!(
            SnowflakeConnection::new(
                "snowflake://acct.snowflakecomputing.com/?private_key_file=missing.pem",
                None
            )
            .await
            .is_err()
        );
        // Malformed header (CR/LF in token)
        assert!(
            SnowflakeConnection::new(
                "snowflake://acct.snowflakecomputing.com/",
                Some("bad\r\ntoken".to_string())
            )
            .await
            .is_err()
        );
        let custom_port = SnowflakeConnection::new(
            "snowflake://user:tok@acct.snowflakecomputing.com:8443/",
            Some("tok".to_string()),
        )
        .await?;
        assert_eq!(
            custom_port.base_url,
            "https://acct.snowflakecomputing.com:8443/api/v2/statements"
        );
        // Malformed public key PEM
        assert!(public_key_fingerprint("not-a-valid-pem").is_err());

        let url = "snowflake://user:token@acct.snowflakecomputing.com/";
        let mut conn = TypedDriver::connect(&driver, url).await?;
        assert_eq!(conn.url(), url);
        assert!(conn.dialect().is::<SnowflakeDialect>());
        let metadata = conn.metadata().await?;
        assert_eq!(metadata.catalogs().len(), 0);

        let dyn_conn = DynDriver::connect(&driver, url).await?;
        assert_eq!(dyn_conn.url(), url);
        Ok(())
    }

    #[tokio::test]
    async fn test_keypair_connection_from_files_and_errors() {
        let keypair = RS256KeyPair::generate(2048).expect("generate keypair");
        let priv_pem = keypair.to_pem().expect("priv pem");
        let pub_pem = keypair.public_key().to_pem().expect("pub pem");

        let dir = tempfile::tempdir().expect("tempdir");
        let priv_path = dir.path().join("priv.pem");
        let pub_path = dir.path().join("pub.pem");
        let bad_path = dir.path().join("bad.pem");
        std::fs::write(&priv_path, &priv_pem).expect("write priv");
        std::fs::write(&pub_path, &pub_pem).expect("write pub");
        std::fs::write(&bad_path, "not-a-pem").expect("write bad");

        let make_url = |priv_p: &Path, pub_p: &Path| -> String {
            Url::parse_with_params(
                "snowflake://acct.snowflakecomputing.com/",
                [
                    ("user", "testuser"),
                    ("private_key_file", priv_p.to_string_lossy().as_ref()),
                    ("public_key_file", pub_p.to_string_lossy().as_ref()),
                ],
            )
            .expect("url")
            .to_string()
        };

        let ok_url = make_url(&priv_path, &pub_path);
        let conn = SnowflakeConnection::new(&ok_url, None).await.expect("conn");
        assert!(format!("{conn:?}").contains("KeyPair"));

        let missing_pub = make_url(&priv_path, &dir.path().join("nonexistent.pem"));
        assert!(SnowflakeConnection::new(&missing_pub, None).await.is_err());

        let bad_priv = make_url(&bad_path, &pub_path);
        let bad_priv_err = SnowflakeConnection::new(&bad_priv, None)
            .await
            .expect_err("bad priv");
        assert!(
            bad_priv_err.to_string().contains("Malformed"),
            "unexpected error: {bad_priv_err}"
        );

        let bad_pub = make_url(&priv_path, &bad_path);
        assert!(SnowflakeConnection::new(&bad_pub, None).await.is_err());
    }

    async fn mount_statement_once(mock: &MockServer, response: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(response)
            .up_to_n_times(1)
            .mount(mock)
            .await;
    }

    #[tokio::test]
    async fn test_execute_error_and_status_paths() -> Result<()> {
        let mock = MockServer::start().await;
        let database_url = "snowflake://abc123.snowflakecomputing.com/?user=test";
        let mut connection =
            SnowflakeConnection::new(database_url, Some("auth_token".to_string())).await?;

        // Network error (unreachable port)
        connection.set_base_url("http://127.0.0.1:1");
        assert!(connection.execute("DELETE FROM t", ()).await.is_err());

        connection.set_base_url(&mock.uri());

        // Execute: HTTP 500 and non-JSON return Err; empty/DDL status responses return Ok(0)
        mount_statement_once(&mock, ResponseTemplate::new(500)).await;
        assert!(connection.execute("DELETE FROM t", (1i32,)).await.is_err());

        mount_statement_once(
            &mock,
            ResponseTemplate::new(200).set_body_string("not-json"),
        )
        .await;
        assert!(connection.execute("DELETE FROM t", ()).await.is_err());

        mount_statement_once(
            &mock,
            ResponseTemplate::new(200).set_body_json(json!({"data": []})),
        )
        .await;
        assert_eq!(connection.execute("USE SCHEMA PUBLIC", ()).await?, 0);

        mount_statement_once(
            &mock,
            ResponseTemplate::new(200)
                .set_body_json(json!({"data": [["Table FOO successfully created."]]})),
        )
        .await;
        assert_eq!(
            connection.execute("CREATE TABLE FOO (id INT)", ()).await?,
            0
        );

        mount_statement_once(
            &mock,
            ResponseTemplate::new(200).set_body_json(json!({
                "stats": {"numRowsInserted": 4, "numRowsUpdated": 1},
                "data": [["5"]]
            })),
        )
        .await;
        assert_eq!(connection.execute("MERGE INTO FOO ...", ()).await?, 5);
        Ok(())
    }

    #[tokio::test]
    async fn test_query_error_paths_and_single_partition() -> Result<()> {
        let mock = MockServer::start().await;
        let database_url = "snowflake://abc123.snowflakecomputing.com/?user=test";
        let mut connection =
            SnowflakeConnection::new(database_url, Some("auth_token".to_string())).await?;
        connection.set_base_url(&mock.uri());

        // Query: HTTP 500, invalid JSON, missing handle/partitionInfo/rowType/data
        mount_statement_once(&mock, ResponseTemplate::new(500)).await;
        assert!(connection.query("SELECT 1", ()).await.is_err());

        mount_statement_once(
            &mock,
            ResponseTemplate::new(200).set_body_string("not-json"),
        )
        .await;
        assert!(connection.query("SELECT 1", ()).await.is_err());

        mount_statement_once(
            &mock,
            ResponseTemplate::new(200).set_body_json(json!({"data": []})),
        )
        .await;
        assert!(connection.query("SELECT 1", ()).await.is_err());

        mount_statement_once(
            &mock,
            ResponseTemplate::new(200).set_body_json(json!({
                "statementHandle": "h",
                "resultSetMetaData": { "rowType": [] },
                "data": []
            })),
        )
        .await;
        assert!(connection.query("SELECT 1", ()).await.is_err());

        mount_statement_once(
            &mock,
            ResponseTemplate::new(200).set_body_json(json!({
                "statementHandle": "h",
                "resultSetMetaData": { "partitionInfo": [{}] },
                "data": []
            })),
        )
        .await;
        assert!(connection.query("SELECT 1", ()).await.is_err());

        mount_statement_once(
            &mock,
            ResponseTemplate::new(200).set_body_json(json!({
                "statementHandle": "h",
                "resultSetMetaData": { "partitionInfo": [{}], "rowType": [] }
            })),
        )
        .await;
        assert!(connection.query("SELECT 1", ()).await.is_err());

        // A malformed column definition should fail before the first page is decoded.
        mount_statement_once(
            &mock,
            ResponseTemplate::new(200).set_body_json(json!({
                "statementHandle": "h",
                "resultSetMetaData": {"partitionInfo": [{}], "rowType": [{"name":"missing_type"}]},
                "data": []
            })),
        )
        .await;
        assert!(connection.query("SELECT 1", ()).await.is_err());

        // Query: single partition (fetcher = None)
        mount_statement_once(
            &mock,
            ResponseTemplate::new(200).set_body_json(json!({
                "statementHandle": "h",
                "resultSetMetaData": {
                    "partitionInfo": [{"rowCount": 1}],
                    "rowType": [{"name": "txt", "type": "text", "scale": null}]
                },
                "data": [["only"]]
            })),
        )
        .await;
        let mut res = connection.query("SELECT 'only'", ()).await?;
        let row = res.next().await?.expect("expected row");
        assert_eq!(row.get_ref(0)?, ValueRef::Str("only"));
        assert!(res.next().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_http_202_async_polling_and_debug_redaction() -> Result<()> {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({
                "statementHandle": "async-handle-1",
                "statementStatusUrl": "/api/v2/statements/async-handle-1",
                "message": "Asynchronous execution in progress."
            })))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v2/statements/async-handle-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statementHandle": "async-handle-1",
                "data": [["Table ASYNC_T successfully created."]]
            })))
            .expect(1)
            .mount(&mock)
            .await;

        let url = "snowflake://alice%2B1:secret%2Ftoken@acct.snowflakecomputing.com/?timeout=120";
        let mut conn = TypedDriver::connect(&Driver, url).await?;
        assert_eq!(conn.statement_timeout_secs, 120);
        let debug_str = format!("{conn:?}");
        assert!(!debug_str.contains("secret%2Ftoken"));
        assert!(!debug_str.contains("secret/token"));

        conn.set_base_url(&mock.uri());
        assert_eq!(conn.execute("CREATE TABLE ASYNC_T (id INT)", ()).await?, 0);

        // Cross-origin statementStatusUrl is rejected
        assert!(
            conn.resolve_status_url("https://evil.example.com/steal")
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_timeout_url_parameter_configures_poll_and_request_timeouts() -> Result<()> {
        let default_conn = SnowflakeConnection::new(
            "snowflake://acct.snowflakecomputing.com/?user=test",
            Some("tok".to_string()),
        )
        .await?;
        assert_eq!(
            default_conn.statement_timeout_secs,
            DEFAULT_STATEMENT_TIMEOUT_SECS
        );
        assert_eq!(default_conn.poll_timeout, DEFAULT_POLL_TIMEOUT);
        assert_eq!(default_conn.request_timeout, REQUEST_TIMEOUT);

        let zero_conn = SnowflakeConnection::new(
            "snowflake://acct.snowflakecomputing.com/?user=test&timeout=0",
            Some("tok".to_string()),
        )
        .await?;
        assert_eq!(zero_conn.statement_timeout_secs, 0);
        assert_eq!(zero_conn.poll_timeout, DEFAULT_POLL_TIMEOUT);
        assert_eq!(zero_conn.request_timeout, REQUEST_TIMEOUT);

        let short_conn = SnowflakeConnection::new(
            "snowflake://acct.snowflakecomputing.com/?user=test&timeout=5",
            Some("tok".to_string()),
        )
        .await?;
        assert_eq!(short_conn.statement_timeout_secs, 5);
        assert_eq!(short_conn.poll_timeout, StdDuration::from_secs(5));
        assert_eq!(short_conn.request_timeout, StdDuration::from_secs(5));

        let long_conn = SnowflakeConnection::new(
            "snowflake://acct.snowflakecomputing.com/?user=test&timeout=600",
            Some("tok".to_string()),
        )
        .await?;
        assert_eq!(long_conn.statement_timeout_secs, 600);
        assert_eq!(long_conn.poll_timeout, StdDuration::from_secs(600));
        assert_eq!(long_conn.request_timeout, REQUEST_TIMEOUT);

        assert!(
            SnowflakeConnection::new(
                "snowflake://acct.snowflakecomputing.com/?user=test&timeout=notanumber",
                Some("tok".to_string()),
            )
            .await
            .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_short_timeout_enforces_poll_deadline_and_cancels_statement() -> Result<()> {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({
                "statementHandle": "slow-handle-1",
                "statementStatusUrl": "/api/v2/statements/slow-handle-1",
                "message": "Asynchronous execution in progress."
            })))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/api/v2/statements/slow-handle-1"))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({
                "statementHandle": "slow-handle-1",
                "statementStatusUrl": "/api/v2/statements/slow-handle-1",
                "message": "Still running."
            })))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v2/statements/slow-handle-1/cancel"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"code": "090001"})))
            .expect(1)
            .mount(&mock)
            .await;

        let mut conn = SnowflakeConnection::new(
            "snowflake://acct.snowflakecomputing.com/?user=test&timeout=1",
            Some("tok".to_string()),
        )
        .await?;
        conn.set_base_url(&mock.uri());

        let started = Instant::now();
        let err = conn
            .execute("SELECT SYSTEM$WAIT(60)", ())
            .await
            .expect_err("expected polling timeout");
        assert!(
            matches!(err.kind(), rsql_driver::ErrorKind::Cancelled(_)),
            "expected Cancelled error, got {err:?}"
        );
        assert!(
            started.elapsed() < StdDuration::from_secs(5),
            "polling timeout should fire near 1s, took {:?}",
            started.elapsed()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_short_timeout_bounds_initial_http_request() -> Result<()> {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(StdDuration::from_secs(5))
                    .set_body_json(json!({"data": []})),
            )
            .mount(&mock)
            .await;

        let mut conn = SnowflakeConnection::new(
            "snowflake://acct.snowflakecomputing.com/?user=test&timeout=1",
            Some("tok".to_string()),
        )
        .await?;
        conn.set_base_url(&mock.uri());

        let started = Instant::now();
        let err = conn
            .execute("SELECT 1", ())
            .await
            .expect_err("expected HTTP request timeout");
        assert!(
            started.elapsed() < StdDuration::from_secs(4),
            "HTTP request timeout should fire near 1s, took {:?} ({err})",
            started.elapsed()
        );
        Ok(())
    }

    #[tokio::test]
    #[expect(
        clippy::too_many_lines,
        reason = "comprehensive key file path validation and size-bound regression tests"
    )]
    async fn test_key_file_validation_and_size_bounds() -> Result<()> {
        let keypair = RS256KeyPair::generate(2048).map_err(|error| Error::io(error.to_string()))?;
        let priv_pem = keypair
            .to_pem()
            .map_err(|error| Error::io(error.to_string()))?;
        let pub_pem = keypair
            .public_key()
            .to_pem()
            .map_err(|error| Error::io(error.to_string()))?;

        let dir = tempfile::tempdir()?;
        let valid_priv = dir.path().join("valid_priv.pem");
        let valid_pub = dir.path().join("valid_pub.pem");
        std::fs::write(&valid_priv, &priv_pem)?;
        std::fs::write(&valid_pub, &pub_pem)?;

        let make_url = |priv_raw: &str, pub_raw: &str| -> String {
            Url::parse_with_params(
                "snowflake://acct.snowflakecomputing.com/",
                [
                    ("user", "testuser"),
                    ("private_key_file", priv_raw),
                    ("public_key_file", pub_raw),
                ],
            )
            .expect("valid test URL")
            .to_string()
        };
        let valid_priv_str = valid_priv.to_string_lossy().into_owned();
        let valid_pub_str = valid_pub.to_string_lossy().into_owned();

        // Empty and NUL-byte paths must be rejected for both private_key_file and public_key_file
        for bad_path in ["", "key\0.pem"] {
            let path = Path::new(bad_path);
            assert!(validate_key_file_path(path, "private_key_file").is_err());
            assert!(validate_key_file_path(path, "public_key_file").is_err());
            assert!(
                read_key_file_bounded(path, "private_key_file")
                    .await
                    .is_err()
            );
            assert!(
                SnowflakeConnection::new(&make_url(bad_path, &valid_pub_str), None)
                    .await
                    .is_err()
            );
            assert!(
                SnowflakeConnection::new(&make_url(&valid_priv_str, bad_path), None)
                    .await
                    .is_err()
            );
        }

        #[cfg(target_os = "windows")]
        for bad_path in [
            r"\\attacker\share\key.pem",
            "//attacker/share/key.pem",
            r"/\attacker\share\key.pem",
            r"\/attacker/share/key.pem",
            r"\\?\C:\key.pem",
            r"\\.\pipe\foo",
            "//./pipe/foo",
            "//?/C:/key.pem",
            r"\\?\UNC\attacker\share\key.pem",
            "CON",
            "AUX.pem",
            r"C:\tmp\NUL.pem",
            r"C:\tmp\COM1.pem",
            "COM\u{00B9}.pem",
            "C:CON",
        ] {
            let path = Path::new(bad_path);
            assert!(
                validate_key_file_path(path, "private_key_file").is_err(),
                "expected Windows path rejection for {bad_path}"
            );
            assert!(
                read_key_file_bounded(path, "private_key_file")
                    .await
                    .is_err(),
                "expected read_key_file_bounded rejection for {bad_path}"
            );
            assert!(
                SnowflakeConnection::new(&make_url(bad_path, &valid_pub_str), None)
                    .await
                    .is_err(),
                "expected private_key_file rejection for {bad_path}"
            );
            assert!(
                SnowflakeConnection::new(&make_url(&valid_priv_str, bad_path), None)
                    .await
                    .is_err(),
                "expected public_key_file rejection for {bad_path}"
            );
        }

        // Non-regular file (directory) must be refused
        let dir_str = dir.path().to_string_lossy().into_owned();
        assert!(
            read_key_file_bounded(dir.path(), "private_key_file")
                .await
                .is_err()
        );
        assert!(
            SnowflakeConnection::new(&make_url(&dir_str, &valid_pub_str), None)
                .await
                .is_err()
        );
        assert!(
            SnowflakeConnection::new(&make_url(&valid_priv_str, &dir_str), None)
                .await
                .is_err()
        );

        // Exact-limit key file (1 MiB) passes size check and reaches PEM parsing
        let exact_path = dir.path().join("exact.pem");
        let exact_len =
            usize::try_from(MAX_KEY_FILE_BYTES).map_err(|error| Error::io(error.to_string()))?;
        std::fs::write(&exact_path, vec![b' '; exact_len])?;
        let exact_contents = read_key_file_bounded(&exact_path, "private_key_file").await?;
        assert_eq!(exact_contents.len(), exact_len);

        let exact_str = exact_path.to_string_lossy().into_owned();
        let exact_priv_err = SnowflakeConnection::new(&make_url(&exact_str, &valid_pub_str), None)
            .await
            .expect_err("expected PEM parse error for whitespace-only 1 MiB private key");
        assert!(
            exact_priv_err.to_string().contains("Malformed"),
            "unexpected error: {exact_priv_err}"
        );
        let exact_pub_err = SnowflakeConnection::new(&make_url(&valid_priv_str, &exact_str), None)
            .await
            .expect_err("expected PEM parse error for whitespace-only 1 MiB public key");
        assert!(
            exact_pub_err.to_string().contains("Malformed"),
            "unexpected error: {exact_pub_err}"
        );

        // Oversized key file (> 1 MiB) must be refused before PEM parsing
        let oversized_path = dir.path().join("oversized.pem");
        let oversized_len = usize::try_from(MAX_KEY_FILE_BYTES + 1)
            .map_err(|error| Error::io(error.to_string()))?;
        std::fs::write(&oversized_path, vec![b' '; oversized_len])?;
        let oversized_str = oversized_path.to_string_lossy().into_owned();

        let err = read_key_file_bounded(&oversized_path, "private_key_file")
            .await
            .expect_err("expected oversized key file error");
        assert!(
            err.to_string().contains("exceeds maximum allowed size"),
            "unexpected error: {err}"
        );
        let priv_err = SnowflakeConnection::new(&make_url(&oversized_str, &valid_pub_str), None)
            .await
            .expect_err("expected oversized private_key_file error");
        assert!(
            priv_err
                .to_string()
                .contains("exceeds maximum allowed size"),
            "unexpected error: {priv_err}"
        );
        let pub_err = SnowflakeConnection::new(&make_url(&valid_priv_str, &oversized_str), None)
            .await
            .expect_err("expected oversized public_key_file error");
        assert!(
            pub_err.to_string().contains("exceeds maximum allowed size"),
            "unexpected error: {pub_err}"
        );

        // Invalid UTF-8 key file must be rejected cleanly
        let non_utf8_path = dir.path().join("invalid_utf8.pem");
        std::fs::write(&non_utf8_path, [0xffu8, 0xfe, 0xfd])?;
        let utf8_err = read_key_file_bounded(&non_utf8_path, "private_key_file")
            .await
            .expect_err("expected UTF-8 validation error");
        assert!(
            utf8_err.to_string().contains("not valid UTF-8"),
            "unexpected error: {utf8_err}"
        );

        Ok(())
    }
}
