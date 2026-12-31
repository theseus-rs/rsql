use aws_config::Region;
use aws_credential_types::Credentials;
use percent_encoding::percent_decode_str;
use rsql_driver::{Error, Result};
use url::{Host, Url};

pub(crate) const DEFAULT_CATALOG: &str = "AwsDataCatalog";

#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub(crate) credentials: Option<Credentials>,
    pub(crate) region: Option<Region>,
    pub(crate) endpoint_url: Option<String>,
    pub(crate) catalog: String,
    pub(crate) database: Option<String>,
    pub(crate) workgroup: Option<String>,
    pub(crate) output_location: Option<String>,
}

impl Config {
    #[expect(
        clippy::too_many_lines,
        reason = "URL option parsing and ambient-credential validation stay cohesive in one constructor"
    )]
    pub(crate) fn from_url(url: &str) -> Result<Self> {
        let parsed = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        if parsed.scheme() != "athena" {
            return Err(Error::invalid_url(format!(
                "expected athena URL scheme, found {}",
                parsed.scheme()
            )));
        }

        let username = (!parsed.username().is_empty())
            .then(|| decode_component(parsed.username(), "access_key_id"))
            .transpose()?;
        let password = parsed
            .password()
            .map(|value| decode_component(value, "secret_access_key"))
            .transpose()?;
        if username.is_some() != password.is_some() {
            return Err(Error::invalid_url(
                "Athena access_key_id and secret_access_key must be provided together".to_string(),
            ));
        }

        let path = parsed.path().trim_matches('/');
        if path.contains('/') {
            return Err(Error::invalid_url(
                "Athena URL path may contain at most one database name".to_string(),
            ));
        }
        let mut database = (!path.is_empty())
            .then(|| decode_component(path, "database"))
            .transpose()?;

        let mut region: Option<String> = None;
        let mut catalog: Option<String> = None;
        let mut workgroup: Option<String> = None;
        let mut output_location: Option<String> = None;
        let mut session_token: Option<String> = None;
        let mut http_scheme: Option<String> = None;
        let mut use_ambient_credentials: Option<bool> = None;

        for (name, value) in parsed.query_pairs() {
            let value = value.into_owned();
            match name.as_ref() {
                "region" => set_non_empty_once(&mut region, value, "region")?,
                "catalog" => set_non_empty_once(&mut catalog, value, "catalog")?,
                "database" => set_non_empty_once(&mut database, value, "database")?,
                "workgroup" => set_non_empty_once(&mut workgroup, value, "workgroup")?,
                "output_location" => {
                    set_non_empty_once(&mut output_location, value, "output_location")?;
                }
                "session_token" => set_non_empty_once(&mut session_token, value, "session_token")?,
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
                            "unsupported Athena scheme {value}; expected http or https"
                        )));
                    }
                    set_once(&mut http_scheme, value, "scheme")?;
                }
                unknown => {
                    return Err(Error::invalid_url(format!(
                        "unsupported Athena URL option: {unknown}"
                    )));
                }
            }
        }

        if session_token.is_some() && username.is_none() {
            return Err(Error::invalid_url(
                "Athena session_token requires explicit access_key_id and secret_access_key in URL"
                    .to_string(),
            ));
        }

        let credentials = match (username, password) {
            (Some(access_key), Some(secret_key)) => Some(Credentials::from_keys(
                access_key,
                secret_key,
                session_token,
            )),
            _ => None,
        };

        if let Some(region_str) = &region {
            validate_aws_region(region_str)?;
        }

        if credentials.is_none() && use_ambient_credentials == Some(false) {
            return Err(Error::invalid_url(
                "Athena use_ambient_credentials=false requires explicit access_key_id and secret_access_key in URL",
            ));
        }

        let use_ambient = use_ambient_credentials.unwrap_or(false);
        let endpoint_url = if let Some(scheme) = http_scheme {
            let host = parsed.host().ok_or_else(|| {
                Error::invalid_url("Athena URL with scheme requires a host".to_string())
            })?;
            if credentials.is_none() {
                if scheme == "http" && !is_loopback_host(&host) {
                    return Err(Error::invalid_url(
                        "Refusing to send ambient AWS credentials over cleartext HTTP to a non-loopback Athena endpoint; provide explicit URL credentials or use scheme=https",
                    ));
                }
                if !use_ambient && !is_trusted_aws_host(&host) {
                    return Err(Error::invalid_url(
                        "Refusing to send ambient AWS credentials to non-AWS Athena endpoint; provide explicit URL credentials or pass ?use_ambient_credentials=true",
                    ));
                }
            }
            let port = parsed
                .port()
                .unwrap_or(if scheme == "http" { 80 } else { 443 });
            Some(format!("{scheme}://{host}:{port}"))
        } else if let Some(host) = parsed.host() {
            if credentials.is_none() && !use_ambient && !is_trusted_aws_host(&host) {
                return Err(Error::invalid_url(
                    "Refusing to send ambient AWS credentials to non-AWS Athena endpoint; provide explicit URL credentials or pass ?use_ambient_credentials=true",
                ));
            }
            let port = parsed.port().unwrap_or(443);
            Some(format!("https://{host}:{port}"))
        } else {
            None
        };

        Ok(Self {
            credentials,
            region: region.map(Region::new),
            endpoint_url,
            catalog: catalog.unwrap_or_else(|| DEFAULT_CATALOG.to_string()),
            database,
            workgroup,
            output_location,
        })
    }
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

fn is_valid_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn validate_aws_region(region: &str) -> Result<()> {
    if !is_valid_dns_label(region) {
        return Err(Error::invalid_url(format!(
            "Invalid Athena AWS region '{region}'; expected a single lowercase DNS label (1..=63 ASCII [a-z0-9-])"
        )));
    }
    Ok(())
}

fn is_trusted_aws_host(host: &Host<&str>) -> bool {
    if is_loopback_host(host) {
        return true;
    }
    if let Host::Domain(domain) = host {
        let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
        let rest = normalized
            .strip_suffix(".amazonaws.com")
            .or_else(|| normalized.strip_suffix(".amazonaws.com.cn"))
            .or_else(|| normalized.strip_suffix(".api.aws"));
        if let Some(prefix) = rest {
            let labels: Vec<&str> = prefix.split('.').collect();
            return match labels.as_slice() {
                ["athena" | "athena-fips", region] => is_valid_dns_label(region),
                [vpce_prefix @ .., "athena", region, "vpce"]
                    if !vpce_prefix.is_empty()
                        && vpce_prefix.iter().all(|l| is_valid_dns_label(l)) =>
                {
                    is_valid_dns_label(region)
                }
                _ => false,
            };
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
        .map_err(|error| Error::invalid_url(format!("invalid UTF-8 in Athena {name}: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parses_athena_urls() -> Result<()> {
        let aws = Config::from_url(
            "athena:///analytics?region=us-east-1&workgroup=wg1&output_location=s3://b/p/",
        )?;
        assert!(aws.credentials.is_none());
        assert_eq!(aws.region.as_ref().map(AsRef::as_ref), Some("us-east-1"));
        assert_eq!(aws.endpoint_url, None);
        assert_eq!(aws.catalog, DEFAULT_CATALOG);
        assert_eq!(aws.database.as_deref(), Some("analytics"));
        assert_eq!(aws.workgroup.as_deref(), Some("wg1"));
        assert_eq!(aws.output_location.as_deref(), Some("s3://b/p/"));

        let local = Config::from_url(
            "athena://ak:sk@127.0.0.1:5000/default?region=us-west-2&scheme=http&catalog=custom&session_token=tok",
        )?;
        let creds = local.credentials.expect("missing credentials");
        assert_eq!(creds.access_key_id(), "ak");
        assert_eq!(creds.secret_access_key(), "sk");
        assert_eq!(creds.session_token(), Some("tok"));
        assert_eq!(local.endpoint_url.as_deref(), Some("http://127.0.0.1:5000"));
        assert_eq!(local.catalog, "custom");

        let https_host = Config::from_url("athena://[::1]/db?scheme=https")?;
        assert_eq!(
            https_host.endpoint_url.as_deref(),
            Some("https://[::1]:443")
        );

        let custom_domain =
            Config::from_url("athena://athena.us-east-1.amazonaws.com?database=d1")?;
        assert_eq!(
            custom_domain.endpoint_url.as_deref(),
            Some("https://athena.us-east-1.amazonaws.com:443")
        );
        assert_eq!(custom_domain.database.as_deref(), Some("d1"));
        Ok(())
    }

    #[test]
    fn test_rejects_invalid_urls() {
        for url in [
            "not a url",
            "athena://%FF:p@host",
            "athena://u:%FF@host",
            "http://localhost/db",
            "athena://onlyuser@localhost",
            "athena://:onlypass@localhost",
            "athena://localhost/db1/db2",
            "athena:///db?scheme=http",
            "athena://localhost?scheme=ftp",
            "athena://localhost?scheme=http&scheme=https",
            "athena://localhost?region=",
            "athena://localhost?catalog=",
            "athena://localhost?database=",
            "athena://localhost/db1?database=db2",
            "athena://localhost?workgroup=",
            "athena://localhost?output_location=",
            "athena://localhost?session_token=",
            "athena://localhost?session_token=orphan_tok",
            "athena://localhost?unknown=1",
            "athena:///%FF",
            "athena://attacker.example.com?scheme=http&region=us-east-1",
            "athena://attacker.example.com?scheme=http&region=us-east-1&use_ambient_credentials=true",
            "athena://attacker.example.com?region=us-east-1",
            "athena://evil.execute-api.us-east-1.amazonaws.com?region=us-east-1",
            "athena://ec2-1-2-3-4.compute-1.amazonaws.com?region=us-east-1",
            "athena:///db?region=us-east-1.attacker",
            "athena:///db?region=-bad",
            "athena://localhost?use_ambient_credentials=maybe",
            "athena://localhost?use_ambient_credentials=true&use_ambient_credentials=false",
            "athena:///analytics?region=us-east-1&use_ambient_credentials=false",
            "athena:///analytics?region=us-east-1&use_ambient_credentials=0",
            "athena://localhost:5000/analytics?region=us-east-1&scheme=http&use_ambient_credentials=false",
            "athena://127.0.0.1:5000/analytics?region=us-east-1&scheme=http&use_ambient_credentials=0",
            "athena://athena.us-east-1.amazonaws.com/analytics?use_ambient_credentials=false",
        ] {
            assert!(Config::from_url(url).is_err(), "expected error for {url}");
        }
        assert!(
            Config::from_url(
                "athena://attacker.example.com?region=us-east-1&use_ambient_credentials=true"
            )
            .is_ok()
        );
        assert!(
            Config::from_url(
                "athena://ak:sk@127.0.0.1:5000/analytics?region=us-east-1&scheme=http&use_ambient_credentials=false"
            )
            .is_ok()
        );
        assert!(
            Config::from_url(
                "athena://ak:sk@athena.us-east-1.amazonaws.com/analytics?use_ambient_credentials=0"
            )
            .is_ok()
        );
        assert!(Config::from_url("athena://athena-fips.us-east-1.amazonaws.com").is_ok());
        assert!(Config::from_url("athena://vpce-1234.athena.us-east-1.vpce.amazonaws.com").is_ok());
    }
}
