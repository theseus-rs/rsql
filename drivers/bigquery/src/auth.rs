use jwt_simple::prelude::{Claims, Duration, RS256KeyPair, RSAKeyPairLike};
#[cfg(target_os = "windows")]
use rsql_driver::is_windows_reserved_device_name;
use rsql_driver::{
    Error, Result, is_private_or_reserved_ip, open_regular_file, redact_url,
    resolve_and_validate_host,
};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::io::Read;
use std::net::IpAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};
use tokio::sync::Mutex;
use url::Url;

const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const BIGQUERY_SCOPE: &str = "https://www.googleapis.com/auth/bigquery";
const TOKEN_REFRESH_MARGIN_SECS: u64 = 60;
const MAX_TOKEN_TTL_SECS: u64 = 86_400;
const TOKEN_REQUEST_TIMEOUT: StdDuration = StdDuration::from_secs(30);
const MAX_CREDENTIALS_FILE_BYTES: u64 = 1024 * 1024;

#[cfg(not(target_family = "wasm"))]
struct TokenSsrfSafeResolver;

#[cfg(not(target_family = "wasm"))]
impl reqwest::dns::Resolve for TokenSsrfSafeResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = resolve_and_validate_host(&host, 0, false)
                .await
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn build_ssrf_safe_token_client() -> Result<reqwest::Client> {
    #[cfg(all(feature = "tls-rustls-ring", not(target_family = "wasm")))]
    crate::connection::install_rustls_ring_provider();
    let builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(TOKEN_REQUEST_TIMEOUT)
        .timeout(TOKEN_REQUEST_TIMEOUT);
    #[cfg(not(target_family = "wasm"))]
    let builder = builder.no_proxy().dns_resolver(TokenSsrfSafeResolver);
    builder
        .build()
        .map_err(|error| Error::io(crate::connection::format_reqwest_error(error)))
}

#[derive(Clone)]
pub(crate) enum AuthProvider {
    None,
    StaticBearer(String),
    ServiceAccount(Arc<ServiceAccountAuth>),
}

impl fmt::Debug for AuthProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::StaticBearer(_) => f.write_str("StaticBearer(***)"),
            Self::ServiceAccount(sa) => f.debug_tuple("ServiceAccount").field(sa).finish(),
        }
    }
}

impl AuthProvider {
    pub(crate) fn uses_https_token_uri(&self) -> bool {
        match self {
            Self::ServiceAccount(sa) => sa.token_uri.starts_with("https://"),
            Self::None | Self::StaticBearer(_) => false,
        }
    }

    pub(crate) async fn authorization_header(
        &self,
        client: &reqwest::Client,
    ) -> Result<Option<String>> {
        match self {
            Self::None => Ok(None),
            Self::StaticBearer(token) => Ok(Some(format!("Bearer {token}"))),
            Self::ServiceAccount(service_account) => {
                let token = service_account.access_token(client).await?;
                Ok(Some(format!("Bearer {token}")))
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct ServiceAccountJson {
    client_email: String,
    private_key: String,
    token_uri: Option<String>,
}

#[derive(Debug, Serialize)]
struct ScopeClaims {
    scope: String,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    expires_in: Option<u64>,
}

struct CachedToken {
    value: String,
    expires_at: Instant,
}

impl fmt::Debug for CachedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedToken")
            .field("value", &"***")
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

pub(crate) struct ServiceAccountAuth {
    client_email: String,
    token_uri: String,
    allow_private_ips: bool,
    key_pair: RS256KeyPair,
    cached: Mutex<Option<CachedToken>>,
}

impl fmt::Debug for ServiceAccountAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceAccountAuth")
            .field("client_email", &self.client_email)
            .field("token_uri", &self.token_uri)
            .finish_non_exhaustive()
    }
}

fn validate_token_uri_static(raw_uri: &str, allow_private_ips: bool) -> Result<Url> {
    let redacted = redact_url(raw_uri);
    let parsed = Url::parse(raw_uri).map_err(|error| {
        Error::invalid_url(format!("invalid BigQuery token_uri '{redacted}': {error}"))
    })?;
    if !allow_private_ips && parsed.scheme() != "https" {
        return Err(Error::invalid_url(format!(
            "BigQuery token_uri must use https scheme (got '{}'); pass ?allow_private_ips=true for local testing",
            parsed.scheme()
        )));
    }
    if parsed.scheme() != "https" && parsed.scheme() != "http" {
        return Err(Error::invalid_url(format!(
            "unsupported BigQuery token_uri scheme '{}'",
            parsed.scheme()
        )));
    }
    let host = parsed.host_str().ok_or_else(|| {
        Error::invalid_url(format!("BigQuery token_uri '{redacted}' is missing a host"))
    })?;
    if !allow_private_ips {
        let stripped = host.trim_start_matches('[').trim_end_matches(']');
        let lower = stripped.trim_end_matches('.').to_ascii_lowercase();
        if lower == "localhost" || lower.ends_with(".localhost") {
            return Err(Error::invalid_url(
                "BigQuery token_uri cannot target localhost unless allow_private_ips=true"
                    .to_string(),
            ));
        }
        if let Ok(ip) = stripped.parse::<IpAddr>()
            && is_private_or_reserved_ip(ip)
        {
            return Err(Error::invalid_url(format!(
                "BigQuery token_uri cannot target private/reserved IP {ip} unless allow_private_ips=true"
            )));
        }
        let is_trusted_google_token_host = matches!(
            lower.as_str(),
            "oauth2.googleapis.com" | "accounts.google.com" | "sts.googleapis.com"
        ) || (lower.ends_with(".googleapis.com")
            && lower.len() > ".googleapis.com".len());
        if !is_trusted_google_token_host {
            return Err(Error::invalid_url(format!(
                "BigQuery token_uri host '{lower}' is not a trusted Google OAuth/STS endpoint; pass ?allow_private_ips=true for local testing"
            )));
        }
    }
    Ok(parsed)
}

pub(crate) fn validate_credentials_path(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(Error::invalid_url(
            "BigQuery credentials_file must not be empty",
        ));
    }
    let raw = path.to_string_lossy();
    if raw.contains('\0') {
        return Err(Error::invalid_url(
            "BigQuery credentials_file path cannot contain NUL bytes",
        ));
    }

    #[cfg(target_os = "windows")]
    {
        use std::path::{Component, Prefix};
        let starts_double_sep = raw.starts_with("//")
            || raw.starts_with("\\\\")
            || raw.starts_with("/\\")
            || raw.starts_with("\\/");
        if starts_double_sep {
            return Err(Error::invalid_url(
                "BigQuery credentials_file cannot use UNC or device-namespace paths on Windows",
            ));
        }
        for component in path.components() {
            match component {
                Component::Prefix(prefix) => match prefix.kind() {
                    Prefix::Disk(_) => {}
                    _ => {
                        return Err(Error::invalid_url(
                            "BigQuery credentials_file cannot use UNC or device-namespace paths on Windows",
                        ));
                    }
                },
                Component::Normal(part) => {
                    let part_str = part.to_string_lossy();
                    if is_windows_reserved_device_name(&part_str) {
                        return Err(Error::invalid_url(format!(
                            "BigQuery credentials_file cannot use reserved Windows device name '{part_str}'"
                        )));
                    }
                }
                _ => {}
            }
        }
    }

    Ok(())
}

fn read_credentials_file_sync(path: &Path) -> Result<String> {
    validate_credentials_path(path)?;
    let file = open_regular_file(path).map_err(|error| {
        Error::io(format!(
            "failed to read BigQuery credentials file {}: {error}",
            path.display()
        ))
    })?;
    let meta = file.metadata().map_err(|error| {
        Error::io(format!(
            "failed to inspect BigQuery credentials file {}: {error}",
            path.display()
        ))
    })?;
    if meta.len() > MAX_CREDENTIALS_FILE_BYTES {
        return Err(Error::io(format!(
            "BigQuery credentials file {} exceeds maximum allowed size of {MAX_CREDENTIALS_FILE_BYTES} bytes",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_CREDENTIALS_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            Error::io(format!(
                "failed to read BigQuery credentials file {}: {error}",
                path.display()
            ))
        })?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_CREDENTIALS_FILE_BYTES {
        return Err(Error::io(format!(
            "BigQuery credentials file {} exceeds maximum allowed size of {MAX_CREDENTIALS_FILE_BYTES} bytes",
            path.display()
        )));
    }
    String::from_utf8(bytes).map_err(|error| {
        Error::io(format!(
            "BigQuery credentials file {} is not valid UTF-8: {error}",
            path.display()
        ))
    })
}

impl ServiceAccountAuth {
    pub(crate) async fn from_file(path: &Path, allow_private_ips: bool) -> Result<Self> {
        validate_credentials_path(path)?;
        let path_owned = path.to_path_buf();
        let contents = tokio::task::spawn_blocking(move || read_credentials_file_sync(&path_owned))
            .await
            .map_err(|error| {
                Error::io(format!(
                    "BigQuery credentials file read task failed: {error}"
                ))
            })??;
        Self::from_json_with_policy(&contents, allow_private_ips)
    }

    #[cfg(test)]
    pub(crate) fn from_json(contents: &str) -> Result<Self> {
        Self::from_json_with_policy(contents, false)
    }

    pub(crate) fn from_json_with_policy(contents: &str, allow_private_ips: bool) -> Result<Self> {
        let parsed: ServiceAccountJson = serde_json::from_str(contents).map_err(|error| {
            Error::invalid_url(format!("invalid BigQuery service account JSON: {error}"))
        })?;
        let key_pair = RS256KeyPair::from_pem(&parsed.private_key).map_err(|error| {
            Error::invalid_url(format!(
                "invalid RSA private key in service account JSON: {error}"
            ))
        })?;
        let token_uri = parsed
            .token_uri
            .unwrap_or_else(|| DEFAULT_TOKEN_URI.to_string());
        let _validated = validate_token_uri_static(&token_uri, allow_private_ips)?;
        Ok(Self {
            client_email: parsed.client_email,
            token_uri,
            allow_private_ips,
            key_pair,
            cached: Mutex::new(None),
        })
    }

    fn signing_error(error: impl fmt::Display) -> Error {
        Error::io(format!("failed to sign BigQuery JWT assertion: {error}"))
    }

    fn build_assertion(&self) -> Result<String> {
        let custom = ScopeClaims {
            scope: BIGQUERY_SCOPE.to_string(),
        };
        let claims = Claims::with_custom_claims(custom, Duration::from_mins(60))
            .with_issuer(&self.client_email)
            .with_subject(&self.client_email)
            .with_audience(&self.token_uri);
        self.key_pair.sign(claims).map_err(Self::signing_error)
    }

    async fn access_token(&self, client: &reqwest::Client) -> Result<String> {
        let mut guard = self.cached.lock().await;
        if let Some(cached) = guard.as_ref()
            && Instant::now() < cached.expires_at
        {
            return Ok(cached.value.clone());
        }

        let _parsed_uri = validate_token_uri_static(&self.token_uri, self.allow_private_ips)?;
        let safe_client = if self.allow_private_ips {
            None
        } else {
            Some(build_ssrf_safe_token_client()?)
        };
        let http_client = safe_client.as_ref().unwrap_or(client);

        let assertion = self.build_assertion()?;
        let form_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer")
            .append_pair("assertion", &assertion)
            .finish();
        let response = http_client
            .post(&self.token_uri)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form_body)
            .send()
            .await
            .map_err(|error| {
                Error::io(format!(
                    "BigQuery OAuth2 token request failed: {}",
                    crate::connection::format_reqwest_error(error)
                ))
            })?;
        let status = response.status();
        if !status.is_success() {
            let body = crate::connection::read_bounded_error_text(response).await;
            return Err(Error::io(format!(
                "BigQuery OAuth2 token HTTP {status}: {body}"
            )));
        }
        let token_response: TokenResponse =
            crate::connection::read_bounded_json(response, "BigQuery OAuth2 token response")
                .await?;

        let ttl_secs = token_response
            .expires_in
            .unwrap_or(3600)
            .min(MAX_TOKEN_TTL_SECS)
            .saturating_sub(TOKEN_REFRESH_MARGIN_SECS);
        let now = Instant::now();
        let expires_at = now
            .checked_add(StdDuration::from_secs(ttl_secs))
            .unwrap_or(now);
        *guard = Some(CachedToken {
            value: token_response.access_token.clone(),
            expires_at,
        });
        drop(guard);
        Ok(token_response.access_token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn test_auth_providers_and_service_account_exchange() -> Result<()> {
        let client = crate::connection::test_http_client();
        assert_eq!(
            AuthProvider::None.authorization_header(&client).await?,
            None
        );
        assert_eq!(
            AuthProvider::StaticBearer("tok".to_string())
                .authorization_header(&client)
                .await?,
            Some("Bearer tok".to_string())
        );

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("jwt-bearer"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "ya29.mock-token",
                "expires_in": 3600
            })))
            .expect(1)
            .mount(&mock)
            .await;

        let key_pair = RS256KeyPair::generate(2048).map_err(Error::io_from)?;
        let pem = key_pair.to_pem().map_err(Error::io_from)?;
        let sa_json = json!({
            "client_email": "svc@test-project.iam.gserviceaccount.com",
            "private_key": pem,
            "token_uri": format!("{}/token", mock.uri())
        })
        .to_string();

        let dir = tempfile::tempdir()?;
        let sa_path = dir.path().join("sa.json");
        std::fs::write(&sa_path, &sa_json)?;

        let sa = Arc::new(ServiceAccountAuth::from_file(&sa_path, true).await?);
        assert!(format!("{sa:?}").contains("ServiceAccountAuth"));
        let provider = AuthProvider::ServiceAccount(sa);
        // Debug redacts static bearer tokens
        let static_provider = AuthProvider::StaticBearer("super-secret-token".to_string());
        assert!(!format!("{static_provider:?}").contains("super-secret-token"));
        // First call exchanges JWT; second call hits cache (expect(1) verifies caching)
        assert_eq!(
            provider.authorization_header(&client).await?,
            Some("Bearer ya29.mock-token".to_string())
        );
        assert_eq!(
            provider.authorization_header(&client).await?,
            Some("Bearer ya29.mock-token".to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_service_account_errors() -> Result<()> {
        assert!(
            ServiceAccountAuth::from_file(Path::new("/nonexistent/sa.json"), false)
                .await
                .is_err()
        );
        assert!(ServiceAccountAuth::from_json("not json").is_err());
        assert!(
            ServiceAccountAuth::from_json(r#"{"client_email":"a@b","private_key":"not-a-pem"}"#)
                .is_err()
        );

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
            .mount(&mock)
            .await;

        let key_pair = RS256KeyPair::generate(2048).map_err(Error::io_from)?;
        let pem = key_pair.to_pem().map_err(Error::io_from)?;
        let sa_json = json!({
            "client_email": "svc@test-project.iam.gserviceaccount.com",
            "private_key": pem,
            "token_uri": format!("{}/token", mock.uri())
        })
        .to_string();

        // By default, http:// and private/IMDS token_uri targets are rejected (SSRF protection)
        assert!(ServiceAccountAuth::from_json(&sa_json).is_err());
        for ssrf_uri in [
            "http://oauth2.googleapis.com/token",
            "https://169.254.169.254/latest/meta-data/",
            "https://127.0.0.1/token",
            "https://localhost/token",
            "https://localhost./token",
            "https://sub.localhost/token",
            "https://sub.localhost./token",
            "https://[::1]/token",
            "https://attacker.example/token",
            "https://evil-googleapis.com/token",
        ] {
            let ssrf_json = json!({
                "client_email": "svc@test-project.iam.gserviceaccount.com",
                "private_key": pem,
                "token_uri": ssrf_uri
            })
            .to_string();
            assert!(
                ServiceAccountAuth::from_json(&ssrf_json).is_err(),
                "expected SSRF rejection for {ssrf_uri}"
            );
        }

        let provider = AuthProvider::ServiceAccount(Arc::new(
            ServiceAccountAuth::from_json_with_policy(&sa_json, true)?,
        ));
        let client = crate::connection::test_http_client();
        assert!(provider.authorization_header(&client).await.is_err());

        // Default token_uri fallback when omitted in service account JSON
        let sa_default_uri = json!({
            "client_email": "svc@test-project.iam.gserviceaccount.com",
            "private_key": pem
        })
        .to_string();
        let mut parsed_default = ServiceAccountAuth::from_json(&sa_default_uri)?;
        assert_eq!(parsed_default.token_uri, DEFAULT_TOKEN_URI);
        parsed_default.token_uri = "invalid-url".into();
        let err = parsed_default.access_token(&client).await.unwrap_err();
        assert!(err.to_string().contains("invalid BigQuery token_uri"));
        parsed_default.allow_private_ips = true;
        parsed_default.token_uri = "http://127.0.0.1:1/token".into();
        let err = parsed_default.access_token(&client).await.unwrap_err();
        assert!(err.to_string().contains("OAuth2 token request failed"));

        // Invalid JSON body from OAuth2 token endpoint
        Mock::given(method("POST"))
            .and(path("/bad-token"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{not-json"))
            .mount(&mock)
            .await;
        let sa_bad_json = json!({
            "client_email": "svc@test-project.iam.gserviceaccount.com",
            "private_key": pem,
            "token_uri": format!("{}/bad-token", mock.uri())
        })
        .to_string();
        let bad_provider = AuthProvider::ServiceAccount(Arc::new(
            ServiceAccountAuth::from_json_with_policy(&sa_bad_json, true)?,
        ));
        assert!(bad_provider.authorization_header(&client).await.is_err());
        Ok(())
    }

    #[test]
    fn signing_failure_includes_the_cause() {
        let failure = std::io::Error::other("signer unavailable");
        let error = ServiceAccountAuth::signing_error(failure);
        assert!(
            error
                .to_string()
                .contains("failed to sign BigQuery JWT assertion: signer unavailable")
        );
    }

    #[tokio::test]
    async fn test_credentials_file_validation_and_size_bounds() -> Result<()> {
        assert!(validate_credentials_path(Path::new("")).is_err());
        assert!(validate_credentials_path(Path::new("sa\0.json")).is_err());
        assert!(
            ServiceAccountAuth::from_file(Path::new("sa\0.json"), false)
                .await
                .is_err()
        );

        #[cfg(target_os = "windows")]
        for bad_path in [
            r"\\attacker\share\sa.json",
            "//attacker/share/sa.json",
            r"/\attacker\share\sa.json",
            r"\/attacker/share/sa.json",
            r"\\?\C:\sa.json",
            r"\\.\pipe\foo",
            "//./pipe/foo",
            "//?/C:/sa.json",
            r"\\?\UNC\attacker\share\sa.json",
            "CON",
            "AUX.json",
            r"C:\tmp\NUL.json",
            r"C:\tmp\COM1.json",
            "COM\u{00B9}.json",
        ] {
            let path = Path::new(bad_path);
            assert!(
                validate_credentials_path(path).is_err(),
                "expected Windows path rejection for {bad_path}"
            );
            assert!(
                ServiceAccountAuth::from_file(path, false).await.is_err(),
                "expected from_file rejection for {bad_path}"
            );
        }

        // Non-regular file (directory) must be refused
        let dir = tempfile::tempdir()?;
        assert!(
            ServiceAccountAuth::from_file(dir.path(), false)
                .await
                .is_err()
        );

        // Exact-limit credentials file (1 MiB) passes size check and reaches JSON parsing
        let exact_path = dir.path().join("exact.json");
        let exact_len = usize::try_from(MAX_CREDENTIALS_FILE_BYTES)
            .map_err(|error| Error::io(error.to_string()))?;
        std::fs::write(&exact_path, vec![b' '; exact_len])?;
        let exact_err = ServiceAccountAuth::from_file(&exact_path, false)
            .await
            .expect_err("expected JSON parse error for whitespace-only file");
        assert!(
            exact_err
                .to_string()
                .contains("invalid BigQuery service account JSON"),
            "unexpected error: {exact_err}"
        );

        // Oversized credentials file (> 1 MiB) must be refused before parsing
        let oversized_path = dir.path().join("oversized.json");
        let oversized_len = usize::try_from(MAX_CREDENTIALS_FILE_BYTES + 1)
            .map_err(|error| Error::io(error.to_string()))?;
        std::fs::write(&oversized_path, vec![b' '; oversized_len])?;
        let err = ServiceAccountAuth::from_file(&oversized_path, false)
            .await
            .expect_err("expected oversized credentials file error");
        assert!(
            err.to_string().contains("exceeds maximum allowed size"),
            "unexpected error: {err}"
        );
        Ok(())
    }
}
