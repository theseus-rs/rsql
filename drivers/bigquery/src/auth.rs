use jwt_simple::prelude::{Claims, Duration, RS256KeyPair, RSAKeyPairLike};
use rsql_driver::{Error, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};
use tokio::sync::Mutex;

const DEFAULT_TOKEN_URI: &str = "https://oauth2.googleapis.com/token";
const BIGQUERY_SCOPE: &str = "https://www.googleapis.com/auth/bigquery";
const TOKEN_REFRESH_MARGIN_SECS: u64 = 60;

#[derive(Clone, Debug)]
pub(crate) enum AuthProvider {
    None,
    StaticBearer(String),
    ServiceAccount(Arc<ServiceAccountAuth>),
}

impl AuthProvider {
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

#[derive(Debug)]
struct CachedToken {
    value: String,
    expires_at: Instant,
}

pub(crate) struct ServiceAccountAuth {
    client_email: String,
    token_uri: String,
    key_pair: RS256KeyPair,
    cached: Mutex<Option<CachedToken>>,
}

impl std::fmt::Debug for ServiceAccountAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceAccountAuth")
            .field("client_email", &self.client_email)
            .field("token_uri", &self.token_uri)
            .finish_non_exhaustive()
    }
}

impl ServiceAccountAuth {
    pub(crate) fn from_file(path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(path).map_err(|error| {
            Error::io(format!(
                "failed to read BigQuery credentials file {}: {error}",
                path.display()
            ))
        })?;
        Self::from_json(&contents)
    }

    pub(crate) fn from_json(contents: &str) -> Result<Self> {
        let parsed: ServiceAccountJson = serde_json::from_str(contents).map_err(|error| {
            Error::invalid_url(format!("invalid BigQuery service account JSON: {error}"))
        })?;
        let key_pair = RS256KeyPair::from_pem(&parsed.private_key).map_err(|error| {
            Error::invalid_url(format!(
                "invalid RSA private key in service account JSON: {error}"
            ))
        })?;
        Ok(Self {
            client_email: parsed.client_email,
            token_uri: parsed
                .token_uri
                .unwrap_or_else(|| DEFAULT_TOKEN_URI.to_string()),
            key_pair,
            cached: Mutex::new(None),
        })
    }

    fn signing_error(error: impl std::fmt::Display) -> Error {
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

        let assertion = self.build_assertion()?;
        let form_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer")
            .append_pair("assertion", &assertion)
            .finish();
        let response = client
            .post(&self.token_uri)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form_body)
            .send()
            .await
            .map_err(|error| Error::io(format!("BigQuery OAuth2 token request failed: {error}")))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(Error::io(format!(
                "BigQuery OAuth2 token HTTP {status}: {body}"
            )));
        }
        let token_response: TokenResponse = response.json().await.map_err(|error| {
            Error::io(format!(
                "failed to parse BigQuery OAuth2 token response: {error}"
            ))
        })?;

        let ttl_secs = token_response
            .expires_in
            .unwrap_or(3600)
            .saturating_sub(TOKEN_REFRESH_MARGIN_SECS);
        let expires_at = Instant::now() + StdDuration::from_secs(ttl_secs);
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
        let client = reqwest::Client::new();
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

        let sa = Arc::new(ServiceAccountAuth::from_file(&sa_path)?);
        assert!(format!("{sa:?}").contains("ServiceAccountAuth"));
        let provider = AuthProvider::ServiceAccount(sa);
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
        assert!(ServiceAccountAuth::from_file(Path::new("/nonexistent/sa.json")).is_err());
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

        let provider =
            AuthProvider::ServiceAccount(Arc::new(ServiceAccountAuth::from_json(&sa_json)?));
        let client = reqwest::Client::new();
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
        let bad_provider =
            AuthProvider::ServiceAccount(Arc::new(ServiceAccountAuth::from_json(&sa_bad_json)?));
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
}
