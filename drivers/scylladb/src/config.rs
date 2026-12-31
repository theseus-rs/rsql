use percent_encoding::percent_decode_str;
use rsql_driver::{Error, Result};
use std::path::PathBuf;
use url::{Host, Url};

const DEFAULT_PORT: u16 = 9042;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SslMode {
    Disable,
    VerifyFull,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Config {
    pub(crate) nodes: Vec<String>,
    pub(crate) keyspace: Option<String>,
    pub(crate) username: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) datacenter: Option<String>,
    pub(crate) ssl_mode: SslMode,
    pub(crate) ssl_ca: Option<PathBuf>,
    pub(crate) ssl_cert: Option<PathBuf>,
    pub(crate) ssl_key: Option<PathBuf>,
    pub(crate) client_routes: Vec<String>,
}

impl Config {
    #[expect(
        clippy::too_many_lines,
        reason = "URL parsing validates the complete public option surface together"
    )]
    pub(crate) fn from_url(url: &str) -> Result<Self> {
        let parsed = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        if parsed.scheme() != "scylladb" {
            return Err(Error::invalid_url(format!(
                "expected scylladb URL scheme, found {}",
                parsed.scheme()
            )));
        }

        let host = parsed
            .host()
            .ok_or_else(|| Error::invalid_url("ScyllaDB URL requires a host".to_string()))?;
        let primary_node = format!("{host}:{}", parsed.port().unwrap_or(DEFAULT_PORT));

        let username = (!parsed.username().is_empty())
            .then(|| decode_component(parsed.username(), "username"))
            .transpose()?;
        let password = parsed
            .password()
            .map(|password| decode_component(password, "password"))
            .transpose()?;
        if username.is_some() != password.is_some() {
            return Err(Error::invalid_url(
                "ScyllaDB username and password must be provided together".to_string(),
            ));
        }

        let path = parsed.path().trim_matches('/');
        if path.contains('/') {
            return Err(Error::invalid_url(
                "ScyllaDB URL path may contain only one keyspace".to_string(),
            ));
        }
        let keyspace = (!path.is_empty())
            .then(|| decode_component(path, "keyspace"))
            .transpose()?;

        let mut nodes = vec![primary_node];
        let mut datacenter = None;
        let mut ssl_mode = None;
        let mut ssl_ca = None;
        let mut ssl_cert = None;
        let mut ssl_key = None;
        let mut client_routes = Vec::new();

        for (name, value) in parsed.query_pairs() {
            let value = value.into_owned();
            match name.as_ref() {
                "node" => {
                    if value.is_empty() {
                        return Err(Error::invalid_url("node must not be empty".to_string()));
                    }
                    nodes.push(with_default_port(&value));
                }
                "datacenter" => set_once(&mut datacenter, value, "datacenter")?,
                "sslmode" => {
                    let parsed_mode = match value.as_str() {
                        "disable" => SslMode::Disable,
                        "verify-full" => SslMode::VerifyFull,
                        _ => {
                            return Err(Error::invalid_url(format!(
                                "unsupported sslmode {value}; expected disable or verify-full"
                            )));
                        }
                    };
                    if ssl_mode.replace(parsed_mode).is_some() {
                        return Err(Error::invalid_url(
                            "sslmode may only be specified once".to_string(),
                        ));
                    }
                }
                "ssl_ca" => set_path_once(&mut ssl_ca, value, "ssl_ca")?,
                "ssl_cert" => set_path_once(&mut ssl_cert, value, "ssl_cert")?,
                "ssl_key" => set_path_once(&mut ssl_key, value, "ssl_key")?,
                "client_route" => {
                    if value.is_empty() {
                        return Err(Error::invalid_url(
                            "client_route must not be empty".to_string(),
                        ));
                    }
                    client_routes.push(value);
                }
                unknown => {
                    return Err(Error::invalid_url(format!(
                        "unsupported ScyllaDB URL option: {unknown}"
                    )));
                }
            }
        }

        let all_loopback =
            is_loopback_host(&host) && nodes.iter().skip(1).all(|n| is_loopback_node_addr(n));
        let ssl_mode = ssl_mode.unwrap_or(if all_loopback {
            SslMode::Disable
        } else {
            SslMode::VerifyFull
        });
        if ssl_cert.is_some() != ssl_key.is_some() {
            return Err(Error::invalid_url(
                "ssl_cert and ssl_key must be provided together".to_string(),
            ));
        }
        let has_tls_files = ssl_ca.is_some() || ssl_cert.is_some() || ssl_key.is_some();
        if ssl_mode == SslMode::Disable && has_tls_files {
            return Err(Error::invalid_url(
                "TLS certificate options require sslmode=verify-full".to_string(),
            ));
        }
        if !client_routes.is_empty() && (ssl_mode != SslMode::Disable || has_tls_files) {
            return Err(Error::invalid_url(
                "Client Routes does not currently support TLS; pass ?sslmode=disable explicitly to allow cleartext connections".to_string(),
            ));
        }

        Ok(Self {
            nodes,
            keyspace,
            username,
            password,
            datacenter,
            ssl_mode,
            ssl_ca,
            ssl_cert,
            ssl_key,
            client_routes,
        })
    }
}

fn is_loopback_domain(domain: &str) -> bool {
    let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
    normalized == "localhost" || normalized.ends_with(".localhost")
}

fn is_loopback_host(host: &Host<&str>) -> bool {
    match host {
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
        Host::Domain(domain) => domain
            .parse::<std::net::IpAddr>()
            .map_or_else(|_| is_loopback_domain(domain), |ip| ip.is_loopback()),
    }
}

fn is_loopback_node_addr(node: &str) -> bool {
    let host_part = if let Some(rest) = node.strip_prefix('[') {
        rest.split_once(']').map_or(rest, |(h, _)| h)
    } else if node.parse::<std::net::Ipv6Addr>().is_ok() {
        node
    } else {
        node.rsplit_once(':').map_or(node, |(h, _)| h)
    };
    if let Ok(ip) = host_part.parse::<std::net::IpAddr>() {
        ip.is_loopback()
    } else {
        is_loopback_domain(host_part)
    }
}
fn with_default_port(node: &str) -> String {
    if let Some(rest) = node.strip_prefix('[') {
        if rest.contains("]:") {
            node.to_string()
        } else {
            format!("{node}:{DEFAULT_PORT}")
        }
    } else if node.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{node}]:{DEFAULT_PORT}")
    } else if node.rsplit_once(':').is_some() {
        node.to_string()
    } else {
        format!("{node}:{DEFAULT_PORT}")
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

fn set_path_once(target: &mut Option<PathBuf>, value: String, name: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Error::invalid_url(format!("{name} must not be empty")));
    }
    if target.replace(PathBuf::from(value)).is_some() {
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
        .map_err(|error| Error::invalid_url(format!("invalid UTF-8 in ScyllaDB {name}: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_direct_url() -> Result<()> {
        let config = Config::from_url(
            "scylladb://user:secret@db.example/analytics?node=db2:9142&node=db3&node=[::1]&node=[::1]:9142&datacenter=dc1",
        )?;
        assert_eq!(
            config.nodes,
            [
                "db.example:9042",
                "db2:9142",
                "db3:9042",
                "[::1]:9042",
                "[::1]:9142"
            ]
        );
        assert_eq!(config.keyspace.as_deref(), Some("analytics"));
        assert_eq!(config.username.as_deref(), Some("user"));
        assert_eq!(config.password.as_deref(), Some("secret"));
        assert_eq!(config.datacenter.as_deref(), Some("dc1"));
        Ok(())
    }

    #[test]
    fn parses_tls_and_routes() -> Result<()> {
        let tls = Config::from_url(
            "scylladb://cloud.example?sslmode=verify-full&ssl_ca=ca.pem&ssl_cert=client.pem&ssl_key=client.key",
        )?;
        assert_eq!(tls.ssl_mode, SslMode::VerifyFull);
        assert_eq!(tls.ssl_ca, Some(PathBuf::from("ca.pem")));

        // Remote client_route requires explicit sslmode=disable rather than silently downgrading.
        assert!(
            Config::from_url(
                "scylladb://private.example?client_route=route-a&client_route=route-b"
            )
            .is_err()
        );
        let routes = Config::from_url(
            "scylladb://private.example?client_route=route-a&client_route=route-b&sslmode=disable",
        )?;
        assert_eq!(routes.client_routes, ["route-a", "route-b"]);
        assert_eq!(routes.ssl_mode, SslMode::Disable);

        let local_routes = Config::from_url("scylladb://127.0.0.1?client_route=route-a")?;
        assert_eq!(local_routes.ssl_mode, SslMode::Disable);
        Ok(())
    }

    #[test]
    fn decodes_url_components() -> Result<()> {
        let config = Config::from_url("scylladb://user%40name:p%40ss@localhost/My%20Keyspace")?;
        assert_eq!(config.username.as_deref(), Some("user@name"));
        assert_eq!(config.password.as_deref(), Some("p@ss"));
        assert_eq!(config.keyspace.as_deref(), Some("My Keyspace"));
        Ok(())
    }

    #[test]
    fn rejects_invalid_options() {
        for url in [
            "not a url",
            "scylladb://u:%FF@host",
            "scylladb://host/%FF",
            "http://localhost",
            "scylladb:///nohost",
            "scylladb://user@localhost",
            "scylladb://:pass@localhost",
            "scylladb://%FF:pass@localhost",
            "scylladb://user%ff:pass@localhost",
            "scylladb://localhost?node=",
            "scylladb://localhost?datacenter=dc1&datacenter=dc2",
            "scylladb://localhost?sslmode=invalid",
            "scylladb://localhost?sslmode=require",
            "scylladb://localhost?sslmode=verify-full&sslmode=disable",
            "scylladb://localhost?sslmode=verify-full&ssl_ca=",
            "scylladb://localhost?sslmode=verify-full&ssl_ca=a.pem&ssl_ca=b.pem",
            "scylladb://localhost?ssl_cert=client.pem",
            "scylladb://localhost?ssl_key=client.key",
            "scylladb://localhost?ssl_ca=ca.pem",
            "scylladb://localhost?sslmode=disable&ssl_ca=ca.pem",
            "scylladb://localhost?sslmode=verify-full&client_route=route-a",
            "scylladb://localhost?client_route=",
            "scylladb://localhost?unknown=true",
            "scylladb://localhost/one/two",
        ] {
            assert!(Config::from_url(url).is_err(), "URL should fail: {url}");
        }
    }

    #[test]
    fn parses_ip_hosts_and_ssl_disable() -> Result<()> {
        let ipv4 = Config::from_url("scylladb://127.0.0.1:9142?sslmode=disable&node=[::1]:9042")?;
        assert_eq!(ipv4.nodes, ["127.0.0.1:9142", "[::1]:9042"]);
        assert_eq!(ipv4.ssl_mode, SslMode::Disable);

        let ipv6 = Config::from_url("scylladb://[::1]")?;
        assert_eq!(ipv6.nodes, ["[::1]:9042"]);
        assert_eq!(ipv6.ssl_mode, SslMode::Disable);

        // Remote hosts default to VerifyFull so credentials are never sent in cleartext by default.
        let remote = Config::from_url("scylladb://user:secret@db.example/ks")?;
        assert_eq!(remote.ssl_mode, SslMode::VerifyFull);
        let mixed = Config::from_url("scylladb://127.0.0.1?node=remote.example")?;
        assert_eq!(mixed.ssl_mode, SslMode::VerifyFull);
        Ok(())
    }
}
