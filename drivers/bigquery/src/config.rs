use crate::auth::{AuthProvider, ServiceAccountAuth, validate_credentials_path};
use percent_encoding::percent_decode_str;
use rsql_driver::{Error, Result};
use std::path::PathBuf;
use std::sync::Arc;
use url::Url;

const DEFAULT_HOST: &str = "bigquery.googleapis.com";
const DEFAULT_HTTPS_PORT: u16 = 443;
const DEFAULT_HTTP_PORT: u16 = 9050;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;

#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub(crate) base_url: String,
    pub(crate) project: String,
    pub(crate) dataset: Option<String>,
    pub(crate) location: Option<String>,
    pub(crate) timeout_ms: u64,
    pub(crate) auth: AuthProvider,
}

impl Config {
    pub(crate) async fn from_url(url: &str) -> Result<Self> {
        Self::parse(url, || std::env::var("GOOGLE_APPLICATION_CREDENTIALS").ok()).await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "URL parsing validates the complete BigQuery connection option surface together"
    )]
    async fn parse(url: &str, from_env: impl FnOnce() -> Option<String>) -> Result<Self> {
        let parsed = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        if parsed.scheme() != "bigquery" {
            return Err(Error::invalid_url(format!(
                "expected bigquery URL scheme, found {}",
                parsed.scheme()
            )));
        }

        let (project, dataset) = parse_project_dataset(parsed.path())?;

        let mut http_scheme: Option<String> = None;
        let mut credentials_file: Option<PathBuf> = None;
        let mut access_token: Option<String> = parsed
            .password()
            .map(|value| decode_component(value, "access_token"))
            .transpose()?;
        let mut location: Option<String> = None;
        let mut timeout_ms: Option<u64> = None;
        let mut allow_private_ips = false;

        for (name, value) in parsed.query_pairs() {
            let value = value.into_owned();
            match name.as_ref() {
                "scheme" => {
                    if value != "http" && value != "https" {
                        return Err(Error::invalid_url(format!(
                            "unsupported BigQuery scheme {value}; expected http or https"
                        )));
                    }
                    set_once(&mut http_scheme, value, "scheme")?;
                }
                "credentials_file" => {
                    if value.is_empty() {
                        return Err(Error::invalid_url(
                            "credentials_file must not be empty".to_string(),
                        ));
                    }
                    let path = PathBuf::from(value);
                    validate_credentials_path(&path)?;
                    if credentials_file.replace(path).is_some() {
                        return Err(Error::invalid_url(
                            "credentials_file may only be specified once".to_string(),
                        ));
                    }
                }
                "access_token" => {
                    if value.is_empty() {
                        return Err(Error::invalid_url(
                            "access_token must not be empty".to_string(),
                        ));
                    }
                    set_once(&mut access_token, value, "access_token")?;
                }
                "location" => {
                    if value.is_empty() {
                        return Err(Error::invalid_url("location must not be empty".to_string()));
                    }
                    set_once(&mut location, value, "location")?;
                }
                "timeout_ms" => {
                    let parsed_timeout = value.parse::<u64>().map_err(|error| {
                        Error::invalid_url(format!("invalid timeout_ms {value}: {error}"))
                    })?;
                    if timeout_ms.replace(parsed_timeout).is_some() {
                        return Err(Error::invalid_url(
                            "timeout_ms may only be specified once".to_string(),
                        ));
                    }
                }
                "allow_private_ips" => {
                    allow_private_ips = match value.to_ascii_lowercase().as_str() {
                        "true" | "1" => true,
                        "false" | "0" => false,
                        _ => {
                            return Err(Error::invalid_url(format!(
                                "invalid allow_private_ips value '{value}'; expected true or false"
                            )));
                        }
                    };
                }
                unknown => {
                    return Err(Error::invalid_url(format!(
                        "unsupported BigQuery URL option: {unknown}"
                    )));
                }
            }
        }

        if credentials_file.is_some() && access_token.is_some() {
            return Err(Error::invalid_url(
                "credentials_file and access_token cannot both be specified".to_string(),
            ));
        }

        let http_scheme = http_scheme.unwrap_or_else(|| "https".to_string());
        let host = parsed.host_str().unwrap_or(DEFAULT_HOST);
        let default_port = if http_scheme == "http" {
            DEFAULT_HTTP_PORT
        } else {
            DEFAULT_HTTPS_PORT
        };
        let port = parsed.port().unwrap_or(default_port);
        let base_url = format!("{http_scheme}://{host}:{port}");

        let auth = if let Some(token) = access_token {
            AuthProvider::StaticBearer(token)
        } else if let Some(path) = credentials_file {
            AuthProvider::ServiceAccount(Arc::new(
                ServiceAccountAuth::from_file(&path, allow_private_ips).await?,
            ))
        } else if http_scheme == "https"
            && is_google_bigquery_host(host)
            && let Some(env_path) = from_env()
            && !env_path.is_empty()
        {
            AuthProvider::ServiceAccount(Arc::new(
                ServiceAccountAuth::from_file(&PathBuf::from(env_path), allow_private_ips).await?,
            ))
        } else {
            AuthProvider::None
        };

        Ok(Self {
            base_url,
            project,
            dataset,
            location,
            timeout_ms: timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS),
            auth,
        })
    }
}

fn is_google_bigquery_host(host: &str) -> bool {
    let normalized = host.trim_end_matches('.').to_ascii_lowercase();
    normalized == DEFAULT_HOST || normalized.ends_with(".googleapis.com")
}

fn parse_project_dataset(path: &str) -> Result<(String, Option<String>)> {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        return Err(Error::invalid_url(
            "BigQuery URL requires /<project>[/<dataset>]".to_string(),
        ));
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    match parts.as_slice() {
        [project] => Ok((decode_component(project, "project")?, None)),
        [project, dataset] => Ok((
            decode_component(project, "project")?,
            Some(decode_component(dataset, "dataset")?),
        )),
        _ => Err(Error::invalid_url(
            "BigQuery URL path may contain at most /<project>/<dataset>".to_string(),
        )),
    }
}

fn set_once(target: &mut Option<String>, value: String, name: &str) -> Result<()> {
    if target.replace(value).is_some() {
        return Err(Error::invalid_url(format!(
            "{name} may only be specified once"
        )));
    }
    Ok(())
}

fn decode_component(value: &str, name: &str) -> Result<String> {
    percent_decode_str(value)
        .decode_utf8()
        .map(String::from)
        .map_err(|error| Error::invalid_url(format!("invalid UTF-8 in BigQuery {name}: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_parses_bigquery_urls() -> Result<()> {
        let gcp = Config::from_url(
            "bigquery:///my-project/my_dataset?access_token=tok&location=US&timeout_ms=5000",
        )
        .await?;
        assert_eq!(gcp.base_url, "https://bigquery.googleapis.com:443");
        assert_eq!(gcp.project, "my-project");
        assert_eq!(gcp.dataset.as_deref(), Some("my_dataset"));
        assert_eq!(gcp.location.as_deref(), Some("US"));
        assert_eq!(gcp.timeout_ms, 5000);
        assert!(matches!(gcp.auth, AuthProvider::StaticBearer(_)));
        assert!(!format!("{gcp:?}").contains("tok"));

        let emu = Config::from_url("bigquery://127.0.0.1:9050/test-project?scheme=http").await?;
        assert_eq!(emu.base_url, "http://127.0.0.1:9050");
        assert_eq!(emu.project, "test-project");
        assert_eq!(emu.dataset, None);
        assert_eq!(emu.timeout_ms, DEFAULT_TIMEOUT_MS);
        assert!(matches!(emu.auth, AuthProvider::None));

        let ipv6 = Config::from_url("bigquery://:secret@[::1]/proj?scheme=http").await?;
        assert_eq!(ipv6.base_url, "http://[::1]:9050");
        assert!(matches!(ipv6.auth, AuthProvider::StaticBearer(_)));

        let domain = Config::from_url("bigquery://bq.example.com/proj?scheme=https").await?;
        assert_eq!(domain.base_url, "https://bq.example.com:443");
        assert!(matches!(domain.auth, AuthProvider::None));
        Ok(())
    }

    #[tokio::test]
    async fn test_rejects_invalid_urls() {
        for url in [
            "not a url",
            "bigquery://u:%FF@host/p",
            "http://localhost/proj",
            "bigquery://localhost/",
            "bigquery:///a/b/c",
            "bigquery:///proj?scheme=ftp",
            "bigquery:///proj?scheme=http&scheme=https",
            "bigquery:///proj?credentials_file=",
            "bigquery:///proj?credentials_file=/nonexistent/sa.json",
            "bigquery:///proj?credentials_file=a%00b.json",
            "bigquery:///proj?credentials_file=a&credentials_file=b",
            "bigquery:///proj?access_token=",
            "bigquery:///proj?access_token=a&access_token=b",
            "bigquery:///proj?credentials_file=a&access_token=b",
            "bigquery:///proj?location=",
            "bigquery:///proj?timeout_ms=abc",
            "bigquery:///proj?timeout_ms=1&timeout_ms=2",
            "bigquery:///proj?allow_private_ips=maybe",
            "bigquery:///proj?unknown=1",
            "bigquery:///%FF",
        ] {
            assert!(
                Config::from_url(url).await.is_err(),
                "expected error for {url}"
            );
        }

        #[cfg(target_os = "windows")]
        for url in [
            "bigquery:///proj?credentials_file=%5C%5Cattacker%5Cshare%5Csa.json",
            "bigquery:///proj?credentials_file=//attacker/share/sa.json",
            "bigquery:///proj?credentials_file=%5C%5C.%5Cpipe%5Cfoo",
            "bigquery:///proj?credentials_file=%5C%5C?%5CC:%5Csa.json",
            "bigquery:///proj?credentials_file=CON.json",
        ] {
            assert!(
                Config::from_url(url).await.is_err(),
                "expected Windows error for {url}"
            );
        }
    }

    #[tokio::test]
    async fn test_application_credentials_fallback() -> Result<()> {
        let url = "bigquery:///project";
        assert!(matches!(
            Config::parse(url, || Some(String::new())).await?.auth,
            AuthProvider::None
        ));
        assert!(
            Config::parse(url, || Some("missing-credentials.json".to_string()))
                .await
                .is_err()
        );
        assert!(matches!(
            Config::parse("bigquery://bq.example.com/project?scheme=https", || {
                Some("missing-credentials.json".to_string())
            })
            .await?
            .auth,
            AuthProvider::None
        ));
        Ok(())
    }
}
