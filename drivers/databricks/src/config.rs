use percent_encoding::percent_decode_str;
use rsql_driver::{Error, Result};
use std::fmt;
use url::{Host, Url};

const DEFAULT_HTTPS_PORT: u16 = 443;
const DEFAULT_HTTP_PORT: u16 = 80;
const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 30;
const MIN_NONZERO_WAIT_TIMEOUT_SECS: u64 = 5;
const MAX_WAIT_TIMEOUT_SECS: u64 = 50;

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Config {
    pub(crate) base_url: String,
    pub(crate) warehouse_id: String,
    pub(crate) token: Option<String>,
    pub(crate) catalog: Option<String>,
    pub(crate) schema: Option<String>,
    pub(crate) wait_timeout_secs: u64,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("base_url", &self.base_url)
            .field("warehouse_id", &self.warehouse_id)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("catalog", &self.catalog)
            .field("schema", &self.schema)
            .field("wait_timeout_secs", &self.wait_timeout_secs)
            .finish()
    }
}

impl Config {
    pub(crate) fn from_url(url: &str) -> Result<Self> {
        Self::parse(url, || std::env::var("DATABRICKS_TOKEN").ok())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "URL option parsing and ambient-credential validation stay cohesive in one constructor"
    )]
    fn parse(url: &str, from_env: impl FnOnce() -> Option<String>) -> Result<Self> {
        let parsed = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        if parsed.scheme() != "databricks" {
            return Err(Error::invalid_url(format!(
                "expected databricks URL scheme, found {}",
                parsed.scheme()
            )));
        }

        let host = parsed
            .host()
            .ok_or_else(|| Error::invalid_url("Databricks URL requires a host".to_string()))?;

        let (catalog, schema) = parse_catalog_schema(parsed.path())?;

        let mut token = parsed
            .password()
            .map(|value| decode_component(value, "token"))
            .transpose()?;
        let mut warehouse_id: Option<String> = None;
        let mut http_path_warehouse: Option<String> = None;
        let mut http_scheme: Option<String> = None;
        let mut wait_timeout_secs: Option<u64> = None;
        let mut use_ambient_credentials: Option<bool> = None;

        for (name, value) in parsed.query_pairs() {
            let value = value.into_owned();
            match name.as_ref() {
                "warehouse_id" => set_non_empty_once(&mut warehouse_id, value, "warehouse_id")?,
                "http_path" => {
                    let extracted = extract_warehouse_from_http_path(&value)?;
                    set_non_empty_once(&mut http_path_warehouse, extracted, "http_path")?;
                }
                "token" => set_non_empty_once(&mut token, value, "token")?,
                "use_ambient_credentials" => {
                    let parsed_flag = match value.to_ascii_lowercase().as_str() {
                        "true" | "1" => true,
                        "false" | "0" => false,
                        _ => {
                            return Err(Error::invalid_url(format!(
                                "invalid use_ambient_credentials value '{value}'; expected true or false"
                            )));
                        }
                    };
                    if use_ambient_credentials.replace(parsed_flag).is_some() {
                        return Err(Error::invalid_url(
                            "use_ambient_credentials may only be specified once".to_string(),
                        ));
                    }
                }
                "scheme" => {
                    if value != "http" && value != "https" {
                        return Err(Error::invalid_url(format!(
                            "unsupported Databricks scheme {value}; expected http or https"
                        )));
                    }
                    set_once(&mut http_scheme, value, "scheme")?;
                }
                "wait_timeout" => {
                    let parsed_secs = value.parse::<u64>().map_err(|error| {
                        Error::invalid_url(format!("invalid wait_timeout {value}: {error}"))
                    })?;
                    if parsed_secs != 0
                        && !(MIN_NONZERO_WAIT_TIMEOUT_SECS..=MAX_WAIT_TIMEOUT_SECS)
                            .contains(&parsed_secs)
                    {
                        return Err(Error::invalid_url(format!(
                            "wait_timeout must be 0 or between {MIN_NONZERO_WAIT_TIMEOUT_SECS} and {MAX_WAIT_TIMEOUT_SECS} seconds"
                        )));
                    }
                    if wait_timeout_secs.replace(parsed_secs).is_some() {
                        return Err(Error::invalid_url(
                            "wait_timeout may only be specified once".to_string(),
                        ));
                    }
                }
                unknown => {
                    return Err(Error::invalid_url(format!(
                        "unsupported Databricks URL option: {unknown}"
                    )));
                }
            }
        }

        let resolved_warehouse_id = match (warehouse_id, http_path_warehouse) {
            (Some(wh), Some(path_wh)) if wh != path_wh => {
                return Err(Error::invalid_url(
                    "warehouse_id and http_path specify different warehouse IDs".to_string(),
                ));
            }
            (Some(wh), _) | (None, Some(wh)) => wh,
            (None, None) => {
                return Err(Error::invalid_url(
                    "Databricks URL requires warehouse_id or http_path".to_string(),
                ));
            }
        };

        let http_scheme = http_scheme.unwrap_or_else(|| "https".to_string());
        let default_port = if http_scheme == "http" {
            DEFAULT_HTTP_PORT
        } else {
            DEFAULT_HTTPS_PORT
        };
        let port = parsed.port().unwrap_or(default_port);
        let base_url = format!("{http_scheme}://{host}:{port}");

        if should_load_ambient_token(
            token.is_some(),
            &http_scheme,
            &host,
            use_ambient_credentials,
        )? && let Some(env_token) = from_env()
            && !env_token.is_empty()
        {
            token = Some(env_token);
        }

        Ok(Self {
            base_url,
            warehouse_id: resolved_warehouse_id,
            token,
            catalog,
            schema,
            wait_timeout_secs: wait_timeout_secs.unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS),
        })
    }
}

fn extract_warehouse_from_http_path(path: &str) -> Result<String> {
    let trimmed = path.trim_matches('/');
    let id = trimmed
        .rsplit('/')
        .next()
        .filter(|segment| !segment.is_empty())
        .ok_or_else(|| {
            Error::invalid_url("http_path must contain a warehouse identifier".to_string())
        })?;
    Ok(id.to_string())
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
            "Databricks URL path may contain at most /<catalog>/<schema>".to_string(),
        )),
    }
}

fn should_load_ambient_token(
    has_explicit_token: bool,
    http_scheme: &str,
    host: &Host<&str>,
    use_ambient_credentials: Option<bool>,
) -> Result<bool> {
    if has_explicit_token {
        return Ok(false);
    }
    if http_scheme == "http" && !is_loopback_host(host) && use_ambient_credentials == Some(true) {
        return Err(Error::invalid_url(
            "Refusing to send ambient Databricks credentials over cleartext HTTP to a non-loopback host; provide an explicit token or use scheme=https",
        ));
    }
    let allow_ambient = use_ambient_credentials
        .unwrap_or_else(|| http_scheme == "https" && is_trusted_databricks_host(host))
        && (http_scheme == "https" || is_loopback_host(host));
    Ok(allow_ambient)
}

fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
        Host::Domain(domain) => {
            if let Ok(ip) = domain.parse::<std::net::IpAddr>() {
                return ip.is_loopback();
            }
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            normalized == "localhost" || normalized.ends_with(".localhost")
        }
    }
}

fn is_trusted_databricks_host(host: &Host<&str>) -> bool {
    if is_loopback_host(host) {
        return true;
    }
    let normalized = match host {
        Host::Domain(domain) => domain.trim_end_matches('.').to_ascii_lowercase(),
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => ip.to_string(),
    };
    if normalized.ends_with(".cloud.databricks.com")
        || normalized.ends_with(".azuredatabricks.net")
        || normalized.ends_with(".gcp.databricks.com")
        || normalized.ends_with(".databricks.us")
        || normalized.ends_with(".databricks.mil")
        || normalized.ends_with(".databricks.cn")
    {
        return true;
    }
    if let Ok(env_host) = std::env::var("DATABRICKS_HOST") {
        let trimmed = env_host.trim();
        let parsed_env = Url::parse(trimmed)
            .ok()
            .or_else(|| Url::parse(&format!("https://{trimmed}")).ok());
        let env_domain = parsed_env
            .and_then(|u| {
                u.host().map(|h| match h {
                    Host::Domain(d) => d.trim_end_matches('.').to_ascii_lowercase(),
                    Host::Ipv4(ip) => ip.to_string(),
                    Host::Ipv6(ip) => ip.to_string(),
                })
            })
            .unwrap_or_default();
        if !env_domain.is_empty() && env_domain == normalized {
            return true;
        }
    }
    false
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
        .map_err(|error| Error::invalid_url(format!("invalid UTF-8 in Databricks {name}: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parses_databricks_urls() -> Result<()> {
        let cfg = Config::from_url(
            "databricks://:dapi123@workspace.cloud.databricks.com/main/default?warehouse_id=wh1&wait_timeout=15",
        )?;
        assert_eq!(cfg.base_url, "https://workspace.cloud.databricks.com:443");
        assert_eq!(cfg.warehouse_id, "wh1");
        assert_eq!(cfg.token.as_deref(), Some("dapi123"));
        assert_eq!(cfg.catalog.as_deref(), Some("main"));
        assert_eq!(cfg.schema.as_deref(), Some("default"));
        assert_eq!(cfg.wait_timeout_secs, 15);
        assert!(!format!("{cfg:?}").contains("dapi123"));

        let via_http_path = Config::from_url(
            "databricks://127.0.0.1:8000/demo?http_path=/sql/1.0/warehouses/wh2&scheme=http&token=tok",
        )?;
        assert_eq!(via_http_path.base_url, "http://127.0.0.1:8000");
        assert_eq!(via_http_path.warehouse_id, "wh2");
        assert_eq!(via_http_path.token.as_deref(), Some("tok"));
        assert_eq!(via_http_path.catalog.as_deref(), Some("demo"));
        assert_eq!(via_http_path.schema, None);
        assert_eq!(via_http_path.wait_timeout_secs, DEFAULT_WAIT_TIMEOUT_SECS);

        let matching = Config::from_url(
            "databricks://[::1]?warehouse_id=wh3&http_path=/sql/1.0/warehouses/wh3&scheme=http",
        )?;
        assert_eq!(matching.base_url, "http://[::1]:80");
        assert_eq!(matching.warehouse_id, "wh3");

        // Explicit use_ambient_credentials=false must suppress ambient token even on trusted hosts.
        let no_ambient = Config::from_url(
            "databricks://workspace.cloud.databricks.com?warehouse_id=wh1&use_ambient_credentials=false",
        )?;
        assert_eq!(no_ambient.token, None);

        // Loopback HTTP and HTTPS endpoints may opt in to ambient credentials; explicit token on
        // non-loopback HTTP is also allowed because ambient credentials are not loaded.
        for allowed in [
            "databricks://127.0.0.1:8000?warehouse_id=wh1&scheme=http&use_ambient_credentials=true",
            "databricks://[::1]:8000?warehouse_id=wh1&scheme=http&use_ambient_credentials=1",
            "databricks://localhost:8000?warehouse_id=wh1&scheme=http&use_ambient_credentials=true",
            "databricks://custom.example.com?warehouse_id=wh1&scheme=https&use_ambient_credentials=true",
            "databricks://:explicit_tok@custom.example.com?warehouse_id=wh1&scheme=http&use_ambient_credentials=true",
        ] {
            assert!(
                Config::from_url(allowed).is_ok(),
                "expected ok for {allowed}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_ambient_token_policy() -> Result<()> {
        let remote = Host::Domain("attacker.example.com");
        let trusted = Host::Domain("workspace.cloud.databricks.com");
        let loopback = Host::Domain("localhost");

        assert!(should_load_ambient_token(false, "http", &remote, Some(true)).is_err());
        assert!(should_load_ambient_token(false, "http", &trusted, Some(true)).is_err());
        assert!(!should_load_ambient_token(false, "http", &remote, None)?);
        assert!(!should_load_ambient_token(false, "http", &trusted, None)?);
        assert!(!should_load_ambient_token(
            false,
            "http",
            &remote,
            Some(false)
        )?);
        assert!(!should_load_ambient_token(
            true,
            "http",
            &remote,
            Some(true)
        )?);
        assert!(should_load_ambient_token(
            false,
            "http",
            &loopback,
            Some(true)
        )?);
        assert!(!should_load_ambient_token(false, "http", &loopback, None)?);
        assert!(should_load_ambient_token(false, "https", &trusted, None)?);
        assert!(!should_load_ambient_token(
            false,
            "https",
            &trusted,
            Some(false)
        )?);
        assert!(!should_load_ambient_token(false, "https", &remote, None)?);
        assert!(should_load_ambient_token(
            false,
            "https",
            &remote,
            Some(true)
        )?);
        Ok(())
    }

    #[test]
    fn test_rejects_invalid_urls() {
        for url in [
            "not a url",
            "databricks://u:%FF@host?warehouse_id=w",
            "http://localhost?warehouse_id=wh1",
            "databricks:///nohost?warehouse_id=wh1",
            "databricks://localhost/a/b/c?warehouse_id=wh1",
            "databricks://localhost",
            "databricks://localhost?warehouse_id=",
            "databricks://localhost?warehouse_id=a&warehouse_id=b",
            "databricks://localhost?http_path=",
            "databricks://localhost?warehouse_id=a&http_path=/sql/1.0/warehouses/b",
            "databricks://localhost?warehouse_id=a&token=",
            "databricks://:t1@localhost?warehouse_id=a&token=t2",
            "databricks://localhost?warehouse_id=a&scheme=ftp",
            "databricks://localhost?warehouse_id=a&scheme=http&scheme=https",
            "databricks://localhost?warehouse_id=a&wait_timeout=abc",
            "databricks://localhost?warehouse_id=a&wait_timeout=1",
            "databricks://localhost?warehouse_id=a&wait_timeout=4",
            "databricks://localhost?warehouse_id=a&wait_timeout=60",
            "databricks://localhost?warehouse_id=a&wait_timeout=5&wait_timeout=10",
            "databricks://localhost?warehouse_id=a&unknown=1",
            "databricks://localhost/%FF?warehouse_id=a",
            "databricks://attacker.example.com?warehouse_id=wh1&scheme=http&use_ambient_credentials=true",
            "databricks://attacker.example.com?warehouse_id=wh1&scheme=http&use_ambient_credentials=1",
            "databricks://workspace.cloud.databricks.com?warehouse_id=wh1&scheme=http&use_ambient_credentials=true",
            "databricks://10.0.0.5?warehouse_id=wh1&scheme=http&use_ambient_credentials=true",
            "databricks://localhost?warehouse_id=a&use_ambient_credentials=maybe",
            "databricks://localhost?warehouse_id=a&use_ambient_credentials=true&use_ambient_credentials=false",
        ] {
            assert!(Config::from_url(url).is_err(), "expected error for {url}");
        }
    }

    #[test]
    fn test_token_fallback() -> Result<()> {
        let url = "databricks://workspace.cloud.databricks.com?warehouse_id=w";
        let config = Config::parse(url, || Some("env".to_string()))?;
        assert_eq!(config.token.as_deref(), Some("env"));
        assert!(Config::parse(url, || Some(String::new()))?.token.is_none());
        let config = Config::parse(&format!("{url}&token=explicit"), || Some("env".to_string()))?;
        assert_eq!(config.token.as_deref(), Some("explicit"));
        let untrusted = Config::parse("databricks://host?warehouse_id=w", || {
            Some("env".to_string())
        })?;
        assert!(untrusted.token.is_none());
        Ok(())
    }
}
