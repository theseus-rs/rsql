use base64::{Engine, engine::general_purpose::STANDARD};
use percent_encoding::percent_decode_str;
use rsql_driver::{Error, Result};
use url::Url;

const DEFAULT_HTTPS_PORT: u16 = 443;
const DEFAULT_HTTP_PORT: u16 = 8080;
const DEFAULT_USER: &str = "rsql";
const DEFAULT_SOURCE: &str = "rsql";

#[derive(Clone, Eq, PartialEq)]
pub(crate) enum Auth {
    None,
    Basic(String),
    Bearer(String),
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Basic(_) => f.write_str("Basic(***)"),
            Self::Bearer(_) => f.write_str("Bearer(***)"),
        }
    }
}

impl Auth {
    pub(crate) fn header_value(&self) -> Option<String> {
        match self {
            Self::None => None,
            Self::Basic(encoded) => Some(format!("Basic {encoded}")),
            Self::Bearer(token) => Some(format!("Bearer {token}")),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Config {
    pub(crate) base_url: String,
    pub(crate) user: String,
    pub(crate) auth: Auth,
    pub(crate) catalog: Option<String>,
    pub(crate) schema: Option<String>,
    pub(crate) source: String,
    pub(crate) time_zone: Option<String>,
}

impl Config {
    pub(crate) fn from_url(url: &str) -> Result<Self> {
        let parsed = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        if parsed.scheme() != "trino" {
            return Err(Error::invalid_url(format!(
                "expected trino URL scheme, found {}",
                parsed.scheme()
            )));
        }

        let host = parsed
            .host()
            .ok_or_else(|| Error::invalid_url("Trino URL requires a host".to_string()))?;

        let raw_user = parsed.username();
        let user = if raw_user.is_empty() {
            DEFAULT_USER.to_string()
        } else {
            decode_component(raw_user, "username")?
        };
        let password = parsed
            .password()
            .map(|value| decode_component(value, "password"))
            .transpose()?;

        let (catalog, schema) = parse_catalog_schema(parsed.path())?;

        let mut http_scheme: Option<String> = None;
        let mut source: Option<String> = None;
        let mut time_zone: Option<String> = None;
        let mut access_token: Option<String> = None;

        for (name, value) in parsed.query_pairs() {
            let value = value.into_owned();
            match name.as_ref() {
                "scheme" => {
                    if value != "http" && value != "https" {
                        return Err(Error::invalid_url(format!(
                            "unsupported Trino scheme {value}; expected http or https"
                        )));
                    }
                    set_once(&mut http_scheme, value, "scheme")?;
                }
                "source" => set_non_empty_once(&mut source, value, "source")?,
                "time_zone" => set_non_empty_once(&mut time_zone, value, "time_zone")?,
                "access_token" => set_non_empty_once(&mut access_token, value, "access_token")?,
                unknown => {
                    return Err(Error::invalid_url(format!(
                        "unsupported Trino URL option: {unknown}"
                    )));
                }
            }
        }

        let auth = match (password, access_token) {
            (Some(_), Some(_)) => {
                return Err(Error::invalid_url(
                    "password and access_token cannot both be specified".to_string(),
                ));
            }
            (Some(password), None) => {
                let encoded = STANDARD.encode(format!("{user}:{password}"));
                Auth::Basic(encoded)
            }
            (None, Some(token)) => Auth::Bearer(token),
            (None, None) => Auth::None,
        };

        let http_scheme = http_scheme.unwrap_or_else(|| "https".to_string());
        let default_port = if http_scheme == "http" {
            DEFAULT_HTTP_PORT
        } else {
            DEFAULT_HTTPS_PORT
        };
        let port = parsed.port().unwrap_or(default_port);
        let base_url = format!("{http_scheme}://{host}:{port}");

        Ok(Self {
            base_url,
            user,
            auth,
            catalog,
            schema,
            source: source.unwrap_or_else(|| DEFAULT_SOURCE.to_string()),
            time_zone,
        })
    }
}

fn parse_catalog_schema(path: &str) -> Result<(Option<String>, Option<String>)> {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        return Ok((None, None));
    }
    let parts: Vec<&str> = trimmed.split('/').collect();
    match parts.as_slice() {
        [catalog] => Ok((Some(decode_component(catalog, "catalog")?), None)),
        [catalog, schema] => Ok((
            Some(decode_component(catalog, "catalog")?),
            Some(decode_component(schema, "schema")?),
        )),
        _ => Err(Error::invalid_url(
            "Trino URL path may contain at most /<catalog>/<schema>".to_string(),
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

fn set_non_empty_once(target: &mut Option<String>, value: String, name: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Error::invalid_url(format!("{name} must not be empty")));
    }
    set_once(target, value, name)
}

fn decode_component(value: &str, name: &str) -> Result<String> {
    percent_decode_str(value)
        .decode_utf8()
        .map(String::from)
        .map_err(|error| Error::invalid_url(format!("invalid UTF-8 in Trino {name}: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parses_defaults_and_options() -> Result<()> {
        let cfg = Config::from_url("trino://trino.example.com")?;
        assert_eq!(cfg.base_url, "https://trino.example.com:443");
        assert_eq!(cfg.user, "rsql");
        assert_eq!(cfg.auth, Auth::None);
        assert_eq!(cfg.auth.header_value(), None);
        assert_eq!(cfg.catalog, None);
        assert_eq!(cfg.schema, None);
        assert_eq!(cfg.source, "rsql");
        assert_eq!(cfg.time_zone, None);

        let http = Config::from_url(
            "trino://alice:s%40cret@127.0.0.1/memory/default?scheme=http&source=app&time_zone=UTC",
        )?;
        assert_eq!(http.base_url, "http://127.0.0.1:8080");
        assert_eq!(http.user, "alice");
        assert_eq!(
            http.auth.header_value().as_deref(),
            Some("Basic YWxpY2U6c0BjcmV0")
        );
        assert_eq!(http.catalog.as_deref(), Some("memory"));
        assert_eq!(http.schema.as_deref(), Some("default"));
        assert_eq!(http.source, "app");
        assert_eq!(http.time_zone.as_deref(), Some("UTC"));

        let bearer = Config::from_url("trino://bob@[::1]:8443/iceberg?access_token=tok123")?;
        assert_eq!(bearer.base_url, "https://[::1]:8443");
        assert_eq!(bearer.user, "bob");
        assert_eq!(bearer.auth.header_value().as_deref(), Some("Bearer tok123"));
        assert_eq!(bearer.catalog.as_deref(), Some("iceberg"));
        assert_eq!(bearer.schema, None);

        // Debug output must not expose Basic credentials or Bearer tokens
        let http_debug = format!("{http:?}");
        assert!(!http_debug.contains("YWxpY2U6c0BjcmV0"));
        assert!(!http_debug.contains("s@cret"));
        let bearer_debug = format!("{bearer:?}");
        assert!(!bearer_debug.contains("tok123"));
        Ok(())
    }

    #[test]
    fn test_rejects_invalid_urls() {
        for url in [
            "not a url",
            "trino://u:%FF@host",
            "http://localhost:8080",
            "trino:///nohost",
            "trino://localhost/a/b/c",
            "trino://localhost?scheme=ftp",
            "trino://localhost?scheme=http&scheme=https",
            "trino://localhost?source=",
            "trino://localhost?time_zone=",
            "trino://localhost?access_token=",
            "trino://user:pass@localhost?access_token=tok",
            "trino://localhost?unknown=1",
            "trino://%FF@localhost",
        ] {
            assert!(Config::from_url(url).is_err(), "expected error for {url}");
        }
    }
}
