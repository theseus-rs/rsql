use percent_encoding::percent_decode_str;
use rsql_driver::{Error, Result};
use url::Url;

const DEFAULT_HTTPS_PORT: u16 = 443;
const DEFAULT_HTTP_PORT: u16 = 80;
const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 30;
const MAX_WAIT_TIMEOUT_SECS: u64 = 50;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Config {
    pub(crate) base_url: String,
    pub(crate) warehouse_id: String,
    pub(crate) token: Option<String>,
    pub(crate) catalog: Option<String>,
    pub(crate) schema: Option<String>,
    pub(crate) wait_timeout_secs: u64,
}

impl Config {
    pub(crate) fn from_url(url: &str) -> Result<Self> {
        Self::parse(url, || std::env::var("DATABRICKS_TOKEN").ok())
    }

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

        for (name, value) in parsed.query_pairs() {
            let value = value.into_owned();
            match name.as_ref() {
                "warehouse_id" => set_non_empty_once(&mut warehouse_id, value, "warehouse_id")?,
                "http_path" => {
                    let extracted = extract_warehouse_from_http_path(&value)?;
                    set_non_empty_once(&mut http_path_warehouse, extracted, "http_path")?;
                }
                "token" => set_non_empty_once(&mut token, value, "token")?,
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
                    if parsed_secs > MAX_WAIT_TIMEOUT_SECS {
                        return Err(Error::invalid_url(format!(
                            "wait_timeout must be between 0 and {MAX_WAIT_TIMEOUT_SECS} seconds"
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

        if token.is_none()
            && http_scheme == "https"
            && let Some(env_token) = from_env()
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
            "databricks://localhost?warehouse_id=a&wait_timeout=60",
            "databricks://localhost?warehouse_id=a&wait_timeout=5&wait_timeout=10",
            "databricks://localhost?warehouse_id=a&unknown=1",
            "databricks://localhost/%FF?warehouse_id=a",
        ] {
            assert!(Config::from_url(url).is_err(), "expected error for {url}");
        }
    }

    #[test]
    fn test_token_fallback() -> Result<()> {
        let url = "databricks://host?warehouse_id=w";
        let config = Config::parse(url, || Some("env".to_string()))?;
        assert_eq!(config.token.as_deref(), Some("env"));
        assert!(Config::parse(url, || Some(String::new()))?.token.is_none());
        let config = Config::parse(&format!("{url}&token=explicit"), || Some("env".to_string()))?;
        assert_eq!(config.token.as_deref(), Some("explicit"));
        Ok(())
    }
}
