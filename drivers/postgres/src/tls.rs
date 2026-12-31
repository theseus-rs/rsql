#[cfg(feature = "tls-native-tls")]
mod native_tls_backend;
#[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
mod rustls_backend;

use rsql_driver::{Error, Result, percent_decode};
use std::path::PathBuf;
use tokio_postgres::{Client, NoTls};
use url::Url;

/// Libpq-compatible `sslmode` setting parsed from a PostgreSQL connection URL.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum SslMode {
    Disable,
    Allow,
    #[default]
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl SslMode {
    fn parse(value: &str) -> Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "disable" => Ok(Self::Disable),
            "allow" => Ok(Self::Allow),
            "prefer" => Ok(Self::Prefer),
            "require" => Ok(Self::Require),
            "verify-ca" => Ok(Self::VerifyCa),
            "verify-full" => Ok(Self::VerifyFull),
            other => Err(Error::invalid_url(format!(
                "invalid sslmode '{other}'; expected disable, allow, prefer, require, verify-ca, or verify-full"
            ))),
        }
    }

    const fn requires_tls(self) -> bool {
        matches!(self, Self::Require | Self::VerifyCa | Self::VerifyFull)
    }

    const fn libpq_wire_mode(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Allow | Self::Prefer => "prefer",
            Self::Require | Self::VerifyCa | Self::VerifyFull => "require",
        }
    }
}

/// Parsed TLS options from a PostgreSQL URL (`sslmode`, `sslrootcert`, `sslcert`, `sslkey`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TlsConfig {
    pub(crate) sslmode: SslMode,
    pub(crate) root_cert: Option<PathBuf>,
    pub(crate) client_cert: Option<PathBuf>,
    pub(crate) client_key: Option<PathBuf>,
}

impl TlsConfig {
    pub(crate) const fn disabled() -> Self {
        Self {
            sslmode: SslMode::Disable,
            root_cert: None,
            client_cert: None,
            client_key: None,
        }
    }

    pub(crate) fn from_url(parsed_url: &Url) -> Result<Self> {
        let mut sslmode = SslMode::Prefer;
        let mut root_cert = None;
        let mut client_cert = None;
        let mut client_key = None;

        for (key, value) in parsed_url.query_pairs() {
            let lower = key.to_ascii_lowercase();
            match lower.as_str() {
                "sslmode" => sslmode = SslMode::parse(&value)?,
                "sslrootcert" => {
                    if value.is_empty() {
                        return Err(Error::invalid_url("sslrootcert cannot be empty"));
                    }
                    root_cert = Some(PathBuf::from(value.as_ref()));
                }
                "sslcert" => {
                    if value.is_empty() {
                        return Err(Error::invalid_url("sslcert cannot be empty"));
                    }
                    client_cert = Some(PathBuf::from(value.as_ref()));
                }
                "sslkey" => {
                    if value.is_empty() {
                        return Err(Error::invalid_url("sslkey cannot be empty"));
                    }
                    client_key = Some(PathBuf::from(value.as_ref()));
                }
                _ if lower.contains("ssl") || lower.contains("tls") => {
                    return Err(Error::invalid_url(format!(
                        "Unsupported PostgreSQL TLS parameter '{key}'; use sslmode, sslrootcert, sslcert, or sslkey"
                    )));
                }
                _ => {}
            }
        }

        if client_cert.is_some() != client_key.is_some() {
            return Err(Error::invalid_url(
                "sslcert and sslkey must both be specified together",
            ));
        }

        let has_client_files = client_cert.is_some() || client_key.is_some();
        if has_client_files {
            match sslmode {
                SslMode::Disable => {
                    return Err(Error::invalid_url(
                        "sslcert/sslkey cannot be combined with sslmode=disable",
                    ));
                }
                SslMode::Allow | SslMode::Prefer => sslmode = SslMode::Require,
                SslMode::Require | SslMode::VerifyCa | SslMode::VerifyFull => {}
            }
        }

        if root_cert.is_some() {
            match sslmode {
                SslMode::Disable => {
                    return Err(Error::invalid_url(
                        "sslrootcert cannot be combined with sslmode=disable",
                    ));
                }
                SslMode::Allow | SslMode::Prefer | SslMode::Require => {
                    sslmode = SslMode::VerifyCa;
                }
                SslMode::VerifyCa | SslMode::VerifyFull => {}
            }
        }

        Ok(Self {
            sslmode,
            root_cert,
            client_cert,
            client_key,
        })
    }
}

fn hex_nibble(nibble: u8) -> char {
    if nibble < 10 {
        char::from(b'0' + nibble)
    } else {
        char::from(b'A' + (nibble - 10))
    }
}

fn push_rfc3986_query_component(out: &mut String, value: &str) {
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(hex_nibble(byte >> 4));
            out.push(hex_nibble(byte & 0x0f));
        }
    }
}

/// Normalizes a PostgreSQL URL for `tokio-postgres`, stripping driver-specific and unsupported
/// TLS file query parameters while setting a `tokio-postgres`-compatible `sslmode`.
pub(crate) fn sanitize_libpq_url(url: &str, sslmode: SslMode) -> Result<String> {
    let normalized = if let Some(rest) = url.strip_prefix("postgres://") {
        format!("postgresql://{rest}")
    } else {
        url.to_string()
    };
    let mut parsed = Url::parse(&normalized)?;
    let mut kept_pairs: Vec<(String, String)> = Vec::new();
    if let Some(raw_query) = parsed.query() {
        for segment in raw_query.split('&') {
            if segment.is_empty() {
                continue;
            }
            let (raw_key, raw_value) = segment.split_once('=').unwrap_or((segment, ""));
            let key = percent_decode(raw_key).into_owned();
            if matches!(
                key.to_ascii_lowercase().as_str(),
                "sslmode"
                    | "sslrootcert"
                    | "sslcert"
                    | "sslkey"
                    | "embedded"
                    | "version"
                    | "installation_dir"
            ) {
                continue;
            }
            let value = percent_decode(raw_value).into_owned();
            kept_pairs.push((key, value));
        }
    }

    let mut query = String::new();
    for (key, value) in kept_pairs {
        if !query.is_empty() {
            query.push('&');
        }
        push_rfc3986_query_component(&mut query, &key);
        query.push('=');
        push_rfc3986_query_component(&mut query, &value);
    }
    if !query.is_empty() {
        query.push('&');
    }
    query.push_str("sslmode=");
    query.push_str(sslmode.libpq_wire_mode());
    parsed.set_query(Some(&query));
    Ok(parsed.into())
}

/// Connects to PostgreSQL using `NoTls` or the active TLS backend (`tokio-postgres-rustls` or
/// `postgres-native-tls`) according to `tls_config`.
pub(crate) async fn connect_with_tls(url: &str, tls_config: &TlsConfig) -> Result<Client> {
    if tls_config.sslmode == SslMode::Disable {
        let conn_url = sanitize_libpq_url(url, SslMode::Disable)?;
        return connect_no_tls(&conn_url).await;
    }

    #[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
    {
        let conn_url = sanitize_libpq_url(url, tls_config.sslmode)?;
        rustls_backend::connect_rustls(&conn_url, tls_config).await
    }

    #[cfg(all(
        not(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring")),
        feature = "tls-native-tls"
    ))]
    {
        let conn_url = sanitize_libpq_url(url, tls_config.sslmode)?;
        native_tls_backend::connect_native_tls(&conn_url, tls_config).await
    }

    #[cfg(not(any(
        feature = "tls-rustls-aws-lc-rs",
        feature = "tls-rustls-ring",
        feature = "tls-native-tls"
    )))]
    {
        if tls_config.sslmode.requires_tls()
            || tls_config.root_cert.is_some()
            || tls_config.client_cert.is_some()
        {
            return Err(Error::invalid_url(format!(
                "TLS requested (sslmode={:?}) but rsql_driver_postgres was compiled without a TLS feature; enable tls-rustls-aws-lc-rs, tls-rustls-ring, or tls-native-tls",
                tls_config.sslmode
            )));
        }
        let conn_url = sanitize_libpq_url(url, SslMode::Disable)?;
        connect_no_tls(&conn_url).await
    }
}

pub(crate) fn format_connect_error(error: &tokio_postgres::Error) -> Error {
    use std::error::Error as _;
    let mut msg = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        msg.push_str(": ");
        msg.push_str(&cause.to_string());
        source = cause.source();
    }
    Error::connection(msg)
}

fn spawn_connection(
    connection: impl Future<Output = std::result::Result<(), tokio_postgres::Error>> + Send + 'static,
) {
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            tracing::error!("connection error: {error}");
        }
    });
}

async fn connect_no_tls(conn_url: &str) -> Result<Client> {
    let (client, connection) = tokio_postgres::connect(conn_url, NoTls)
        .await
        .map_err(|error| format_connect_error(&error))?;
    spawn_connection(connection);
    Ok(client)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose,
        IsCa, Issuer, KeyPair, KeyUsagePurpose,
    };
    use rsql_driver::ErrorKind;
    use std::sync::Arc;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls as test_rustls;
    use tokio_rustls::rustls::pki_types::pem::PemObject;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use tokio_rustls::rustls::server::WebPkiClientVerifier;
    use tokio_rustls::rustls::{RootCertStore, ServerConfig};

    const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];

    fn decode_be_u32(bytes: [u8; 4]) -> usize {
        ((u32::from(bytes[0]) << 24)
            | (u32::from(bytes[1]) << 16)
            | (u32::from(bytes[2]) << 8)
            | u32::from(bytes[3])) as usize
    }

    struct TestPki {
        _dir: TempDir,
        ca_path: PathBuf,
        other_ca_path: PathBuf,
        client_cert_path: PathBuf,
        client_key_path: PathBuf,
        server_cert_pem: String,
        server_key_pem: String,
        ca_pem: String,
    }

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn generate_test_pki(server_sans: Vec<String>) -> TestResult<TestPki> {
        let dir = tempfile::tempdir()?;

        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let mut ca_dn = DistinguishedName::new();
        ca_dn.push(DnType::CommonName, "rsql-test-ca");
        ca_params.distinguished_name = ca_dn;
        let ca_key = KeyPair::generate()?;
        let ca_cert = ca_params.self_signed(&ca_key)?;
        let ca_issuer = Issuer::from_params(&ca_params, &ca_key);

        let mut other_ca_params = CertificateParams::default();
        other_ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        other_ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let mut other_ca_dn = DistinguishedName::new();
        other_ca_dn.push(DnType::CommonName, "rsql-untrusted-ca");
        other_ca_params.distinguished_name = other_ca_dn;
        let other_ca_key = KeyPair::generate()?;
        let other_ca_cert = other_ca_params.self_signed(&other_ca_key)?;

        let mut server_params = CertificateParams::new(server_sans)?;
        let mut server_dn = DistinguishedName::new();
        server_dn.push(DnType::CommonName, "rsql-test-server");
        server_params.distinguished_name = server_dn;
        server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let server_key = KeyPair::generate()?;
        let server_cert = server_params.signed_by(&server_key, &ca_issuer)?;

        let mut client_params = CertificateParams::new(vec!["postgres".to_string()])?;
        let mut client_dn = DistinguishedName::new();
        client_dn.push(DnType::CommonName, "postgres");
        client_params.distinguished_name = client_dn;
        client_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let client_key = KeyPair::generate()?;
        let client_cert = client_params.signed_by(&client_key, &ca_issuer)?;

        let ca_path = dir.path().join("ca.pem");
        let other_ca_path = dir.path().join("other_ca.pem");
        let client_cert_path = dir.path().join("client.pem");
        let client_key_path = dir.path().join("client.key");

        let ca_pem = ca_cert.pem();
        std::fs::write(&ca_path, &ca_pem)?;
        std::fs::write(&other_ca_path, other_ca_cert.pem())?;
        std::fs::write(&client_cert_path, client_cert.pem())?;
        std::fs::write(&client_key_path, client_key.serialize_pem())?;

        Ok(TestPki {
            _dir: dir,
            ca_path,
            other_ca_path,
            client_cert_path,
            client_key_path,
            server_cert_pem: server_cert.pem(),
            server_key_pem: server_key.serialize_pem(),
            ca_pem,
        })
    }

    fn build_server_acceptor(pki: &TestPki, require_client_cert: bool) -> TestResult<TlsAcceptor> {
        let provider = Arc::new(test_rustls::crypto::aws_lc_rs::default_provider());
        let cert = CertificateDer::from_pem_slice(pki.server_cert_pem.as_bytes())?;
        let key = PrivateKeyDer::from_pem_slice(pki.server_key_pem.as_bytes())?;
        let builder = ServerConfig::builder_with_provider(Arc::clone(&provider))
            .with_safe_default_protocol_versions()?;
        let config = if require_client_cert {
            let mut roots = RootCertStore::empty();
            let ca = CertificateDer::from_pem_slice(pki.ca_pem.as_bytes())?;
            roots.add(ca)?;
            let verifier =
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider).build()?;
            builder
                .with_client_cert_verifier(verifier)
                .with_single_cert(vec![cert], key)?
        } else {
            builder
                .with_no_client_auth()
                .with_single_cert(vec![cert], key)?
        };
        Ok(TlsAcceptor::from(Arc::new(config)))
    }

    async fn finish_pg_startup<S: AsyncReadExt + AsyncWriteExt + Unpin>(
        stream: &mut S,
        header: Option<[u8; 8]>,
    ) -> std::io::Result<()> {
        let (len, consumed) = if let Some([a, b, c, d, ..]) = header {
            (decode_be_u32([a, b, c, d]), 8)
        } else {
            let mut len_buf = [0u8; 4];
            stream.read_exact(&mut len_buf).await?;
            (decode_be_u32(len_buf), 4)
        };
        if !(consumed..=65_536).contains(&len) {
            return Err(std::io::Error::other("invalid startup packet length"));
        }
        let mut body = vec![0u8; len - consumed];
        stream.read_exact(&mut body).await?;
        let auth_ok_and_ready: [u8; 15] = [
            b'R', 0, 0, 0, 8, 0, 0, 0, 0, // AuthenticationOk
            b'Z', 0, 0, 0, 5, b'I', // ReadyForQuery (idle)
        ];
        stream.write_all(&auth_ok_and_ready).await?;
        stream.flush().await?;
        let mut discard = [0u8; 16];
        drop(stream.read(&mut discard).await);
        Ok(())
    }

    async fn serve_startup(
        mut tcp: tokio::net::TcpStream,
        acceptor: Option<TlsAcceptor>,
    ) -> std::io::Result<()> {
        let mut header = [0u8; 8];
        tcp.read_exact(&mut header).await?;
        if header != SSL_REQUEST {
            return finish_pg_startup(&mut tcp, Some(header)).await;
        }
        if let Some(tls_acceptor) = acceptor {
            tcp.write_all(b"S").await?;
            let mut stream = tls_acceptor.accept(tcp).await?;
            finish_pg_startup(&mut stream, None).await
        } else {
            tcp.write_all(b"N").await?;
            finish_pg_startup(&mut tcp, None).await
        }
    }

    #[tokio::test]
    async fn malformed_startup_and_invalid_connection_are_rejected() {
        let (mut client, mut server) = tokio::io::duplex(8);
        client.write_all(&[0, 0, 0, 3]).await.unwrap();
        assert!(finish_pg_startup(&mut server, None).await.is_err());
        assert!(connect_no_tls("invalid connection string").await.is_err());
    }

    async fn spawn_mock_pg_server(
        acceptor: Option<TlsAcceptor>,
        connections: usize,
    ) -> TestResult<(u16, tokio::task::JoinHandle<()>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let handle = tokio::spawn(async move {
            for _ in 0..connections {
                let (tcp, _) = listener.accept().await.expect("accept test connection");
                // Clients rejecting TLS can disconnect before startup completes.
                drop(tokio::spawn(serve_startup(tcp, acceptor.clone())));
            }
        });
        Ok((port, handle))
    }

    #[test]
    fn test_tls_config_parsing_and_url_sanitization() -> Result<()> {
        let default_url = Url::parse("postgres://user:pass@localhost:5432/db")?;
        let default_cfg = TlsConfig::from_url(&default_url)?;
        assert_eq!(default_cfg.sslmode, SslMode::Prefer);
        assert!(default_cfg.root_cert.is_none());
        assert!(default_cfg.client_cert.is_none());
        assert!(default_cfg.client_key.is_none());

        for (mode_str, expected_mode, expected_wire, requires) in [
            ("disable", SslMode::Disable, "disable", false),
            ("allow", SslMode::Allow, "prefer", false),
            ("prefer", SslMode::Prefer, "prefer", false),
            ("require", SslMode::Require, "require", true),
            ("verify-ca", SslMode::VerifyCa, "require", true),
            ("verify-full", SslMode::VerifyFull, "require", true),
        ] {
            let url = Url::parse(&format!(
                "postgres://user@localhost/db?sslmode={mode_str}&application_name=rsql&embedded=false"
            ))?;
            let cfg = TlsConfig::from_url(&url)?;
            assert_eq!(cfg.sslmode, expected_mode);
            assert_eq!(cfg.sslmode.requires_tls(), requires);

            let sanitized = sanitize_libpq_url(url.as_str(), cfg.sslmode)?;
            assert!(sanitized.starts_with("postgresql://"));
            assert!(sanitized.contains("application_name=rsql"));
            assert!(sanitized.contains(&format!("sslmode={expected_wire}")));
            assert!(!sanitized.contains("embedded"));
        }

        // Specifying sslrootcert upgrades prefer/allow/require to verify-ca and strips cert params
        for mode_str in ["allow", "prefer", "require", "verify-ca"] {
            let url = Url::parse(&format!(
                "postgres://user@localhost/db?sslmode={mode_str}&sslrootcert=/ca.pem&sslcert=/c.pem&sslkey=/c.key"
            ))?;
            let cfg = TlsConfig::from_url(&url)?;
            assert_eq!(cfg.sslmode, SslMode::VerifyCa);
            assert_eq!(cfg.root_cert, Some(PathBuf::from("/ca.pem")));
            assert_eq!(cfg.client_cert, Some(PathBuf::from("/c.pem")));
            assert_eq!(cfg.client_key, Some(PathBuf::from("/c.key")));

            let sanitized = sanitize_libpq_url(url.as_str(), cfg.sslmode)?;
            assert!(sanitized.contains("sslmode=require"));
            assert!(!sanitized.contains("sslrootcert"));
            assert!(!sanitized.contains("sslcert"));
            assert!(!sanitized.contains("sslkey"));
        }

        // Specifying client cert+key without sslrootcert upgrades prefer/allow to require
        let mtls_default = Url::parse("postgres://user@localhost/db?sslcert=/c.pem&sslkey=/c.key")?;
        assert_eq!(
            TlsConfig::from_url(&mtls_default)?.sslmode,
            SslMode::Require
        );

        // Cert options with sslmode=disable, empty cert values, and unknown ssl*/tls* keys fail closed
        for bad_url in [
            "postgres://localhost/db?sslmode=bogus",
            "postgres://localhost/db?sslcert=/c.pem",
            "postgres://localhost/db?sslkey=/c.key",
            "postgres://localhost/db?sslmode=disable&sslrootcert=/ca.pem",
            "postgres://localhost/db?sslmode=disable&sslcert=/c.pem&sslkey=/c.key",
            "postgres://localhost/db?sslrootcert=",
            "postgres://localhost/db?sslcert=&sslkey=/c.key",
            "postgres://localhost/db?ssl-mode=require",
            "postgres://localhost/db?ssl=true",
            "postgres://localhost/db?tls=true",
        ] {
            let parsed = Url::parse(bad_url)?;
            assert!(
                matches!(
                    TlsConfig::from_url(&parsed).map_err(Error::into_kind),
                    Err(ErrorKind::InvalidUrl(_))
                ),
                "expected InvalidUrl for {bad_url}"
            );
        }
        Ok(())
    }

    #[test]
    fn test_sanitize_libpq_url_uses_rfc3986_percent_encoding() -> TestResult<()> {
        use std::str::FromStr;

        let url = "postgres://user@localhost:5432/db?options=-c%20search_path%3Dapp&application_name=my%20app&password=my%20secret%2B1%252&sslmode=verify-full&sslrootcert=/ca.pem";
        let sanitized = sanitize_libpq_url(url, SslMode::VerifyFull)?;
        assert!(
            !sanitized.contains('+'),
            "RFC 3986 query encoding must never emit '+': {sanitized}"
        );
        assert!(
            sanitized.contains("options=-c%20search_path%3Dapp"),
            "options must preserve %20 and %3D: {sanitized}"
        );
        assert!(
            sanitized.contains("application_name=my%20app"),
            "application_name must keep %20: {sanitized}"
        );
        assert!(
            sanitized.contains("password=my%20secret%2B1%252"),
            "password must keep %20, %2B, and %25: {sanitized}"
        );
        assert!(sanitized.ends_with("&sslmode=require"));

        // Verify tokio-postgres Config decodes every query parameter back verbatim.
        let pg_cfg = tokio_postgres::Config::from_str(&sanitized)?;
        assert_eq!(pg_cfg.get_options(), Some("-c search_path=app"));
        assert_eq!(pg_cfg.get_application_name(), Some("my app"));
        assert_eq!(pg_cfg.get_password(), Some(b"my secret+1%2".as_slice()));

        // Literal '+' in input query string is also preserved as literal '+' (%2B), not space.
        let literal_plus = sanitize_libpq_url(
            "postgres://user@localhost/db?password=a+b",
            SslMode::Disable,
        )?;
        assert!(
            literal_plus.contains("password=a%2Bb"),
            "literal '+' must encode as %2B: {literal_plus}"
        );
        let plus_cfg = tokio_postgres::Config::from_str(&literal_plus)?;
        assert_eq!(plus_cfg.get_password(), Some(b"a+b".as_slice()));
        Ok(())
    }

    #[tokio::test]
    async fn test_connect_disable_and_plaintext_server() -> TestResult<()> {
        let (port, server) = spawn_mock_pg_server(None, 3).await?;

        let disable_url = format!("postgres://postgres@127.0.0.1:{port}/db?sslmode=disable");
        let client = connect_with_tls(&disable_url, &TlsConfig::disabled()).await?;
        drop(client);

        let prefer_url = format!("postgres://postgres@127.0.0.1:{port}/db?sslmode=prefer");
        let prefer_cfg = TlsConfig::from_url(&Url::parse(&prefer_url)?)?;
        let client = connect_with_tls(&prefer_url, &prefer_cfg).await?;
        drop(client);

        let require_url = format!("postgres://postgres@127.0.0.1:{port}/db?sslmode=require");
        let require_cfg = TlsConfig::from_url(&Url::parse(&require_url)?)?;
        let res = connect_with_tls(&require_url, &require_cfg).await;
        assert!(res.is_err());

        server.abort();
        Ok(())
    }

    #[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
    #[tokio::test]
    async fn test_rustls_handshake_modes_and_mtls() -> TestResult<()> {
        let pki = generate_test_pki(vec!["localhost".to_string(), "127.0.0.1".to_string()])?;
        let acceptor = build_server_acceptor(&pki, false)?;
        let (port, server) = spawn_mock_pg_server(Some(acceptor), 6).await?;

        let url = format!("postgres://postgres@127.0.0.1:{port}/db?sslmode=prefer");
        let cfg = TlsConfig::from_url(&Url::parse(&url)?)?;
        let client =
            rustls_backend::connect_rustls(&sanitize_libpq_url(&url, cfg.sslmode)?, &cfg).await?;
        drop(client);

        let url = format!("postgres://postgres@127.0.0.1:{port}/db?sslmode=require");
        let cfg = TlsConfig::from_url(&Url::parse(&url)?)?;
        let client =
            rustls_backend::connect_rustls(&sanitize_libpq_url(&url, cfg.sslmode)?, &cfg).await?;
        drop(client);

        let mut vf_url = Url::parse(&format!("postgres://postgres@localhost:{port}/db"))?;
        vf_url
            .query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("sslrootcert", &pki.ca_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&vf_url)?;
        let client = rustls_backend::connect_rustls(
            &sanitize_libpq_url(vf_url.as_str(), cfg.sslmode)?,
            &cfg,
        )
        .await?;
        drop(client);

        let mut bad_ca_url = Url::parse(&format!("postgres://postgres@localhost:{port}/db"))?;
        bad_ca_url
            .query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("sslrootcert", &pki.other_ca_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&bad_ca_url)?;
        assert!(
            rustls_backend::connect_rustls(
                &sanitize_libpq_url(bad_ca_url.as_str(), cfg.sslmode)?,
                &cfg
            )
            .await
            .is_err()
        );

        let mut untrusted_verify_ca_url =
            Url::parse(&format!("postgres://postgres@127.0.0.1:{port}/db"))?;
        untrusted_verify_ca_url
            .query_pairs_mut()
            .append_pair("sslmode", "verify-ca")
            .append_pair("sslrootcert", &pki.other_ca_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&untrusted_verify_ca_url)?;
        assert!(
            rustls_backend::connect_rustls(
                &sanitize_libpq_url(untrusted_verify_ca_url.as_str(), cfg.sslmode)?,
                &cfg
            )
            .await
            .is_err()
        );

        let url = format!("postgres://postgres@127.0.0.1:{port}/db?sslmode=allow");
        let cfg = TlsConfig::from_url(&Url::parse(&url)?)?;
        let client =
            rustls_backend::connect_rustls(&sanitize_libpq_url(&url, cfg.sslmode)?, &cfg).await?;
        drop(client);
        drop(server.await);
        Ok(())
    }

    #[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
    #[tokio::test]
    async fn test_rustls_hostname_mismatch_and_mtls() -> TestResult<()> {
        let pki = generate_test_pki(vec!["localhost".to_string(), "127.0.0.1".to_string()])?;
        let mismatch_pki = generate_test_pki(vec!["other.example.com".to_string()])?;
        let mismatch_acceptor = build_server_acceptor(&mismatch_pki, false)?;
        let (mport, mserver) = spawn_mock_pg_server(Some(mismatch_acceptor), 2).await?;

        let mut vf_mismatch = Url::parse(&format!("postgres://postgres@127.0.0.1:{mport}/db"))?;
        vf_mismatch
            .query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("sslrootcert", &mismatch_pki.ca_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&vf_mismatch)?;
        assert!(
            rustls_backend::connect_rustls(
                &sanitize_libpq_url(vf_mismatch.as_str(), cfg.sslmode)?,
                &cfg
            )
            .await
            .is_err()
        );

        let mut vca_ok = Url::parse(&format!("postgres://postgres@127.0.0.1:{mport}/db"))?;
        vca_ok
            .query_pairs_mut()
            .append_pair("sslmode", "verify-ca")
            .append_pair("sslrootcert", &mismatch_pki.ca_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&vca_ok)?;
        let client = rustls_backend::connect_rustls(
            &sanitize_libpq_url(vca_ok.as_str(), cfg.sslmode)?,
            &cfg,
        )
        .await?;
        drop(client);
        drop(mserver.await);

        let mtls_acceptor = build_server_acceptor(&pki, true)?;
        let (mtls_port, mtls_server) = spawn_mock_pg_server(Some(mtls_acceptor), 2).await?;
        let mut mtls_url = Url::parse(&format!("postgres://postgres@localhost:{mtls_port}/db"))?;
        mtls_url
            .query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("sslrootcert", &pki.ca_path.to_string_lossy())
            .append_pair("sslcert", &pki.client_cert_path.to_string_lossy())
            .append_pair("sslkey", &pki.client_key_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&mtls_url)?;
        let client = rustls_backend::connect_rustls(
            &sanitize_libpq_url(mtls_url.as_str(), cfg.sslmode)?,
            &cfg,
        )
        .await?;
        drop(client);

        // VerifyCa with matching hostname exercises Ok(verified) in VerifyCaWithoutHostname
        let mut vca_match = Url::parse(&format!("postgres://postgres@localhost:{mtls_port}/db"))?;
        vca_match
            .query_pairs_mut()
            .append_pair("sslmode", "verify-ca")
            .append_pair("sslrootcert", &pki.ca_path.to_string_lossy())
            .append_pair("sslcert", &pki.client_cert_path.to_string_lossy())
            .append_pair("sslkey", &pki.client_key_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&vca_match)?;
        let client = rustls_backend::connect_rustls(
            &sanitize_libpq_url(vca_match.as_str(), cfg.sslmode)?,
            &cfg,
        )
        .await?;
        drop(client);
        drop(mtls_server.await);
        Ok(())
    }

    #[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
    #[test]
    fn test_rustls_config_error_paths() -> TestResult<()> {
        let dir = tempfile::tempdir()?;
        let empty = dir.path().join("empty.pem");
        std::fs::write(&empty, "")?;
        let bad_key = dir.path().join("bad.key");
        std::fs::write(&bad_key, "not a pem key")?;
        let bad_pem = dir.path().join("bad_cert.pem");
        std::fs::write(
            &bad_pem,
            "-----BEGIN CERTIFICATE-----\n!!!not-base64!!!\n-----END CERTIFICATE-----\n",
        )?;
        let corrupt_der = dir.path().join("corrupt_der.pem");
        std::fs::write(
            &corrupt_der,
            "-----BEGIN CERTIFICATE-----\nAA==\n-----END CERTIFICATE-----\n",
        )?;

        let pki = generate_test_pki(vec!["localhost".to_string()])?;

        let missing = TlsConfig {
            sslmode: SslMode::VerifyFull,
            root_cert: Some(dir.path().join("missing.pem")),
            client_cert: None,
            client_key: None,
        };
        assert!(rustls_backend::build_rustls_config(&missing).is_err());

        for bad_root in [empty, bad_pem, corrupt_der] {
            let bad_cfg = TlsConfig {
                sslmode: SslMode::VerifyCa,
                root_cert: Some(bad_root),
                client_cert: None,
                client_key: None,
            };
            assert!(rustls_backend::build_rustls_config(&bad_cfg).is_err());
        }

        // System/native root certificates path (root_cert = None)
        let native_cfg = TlsConfig {
            sslmode: SslMode::VerifyFull,
            root_cert: None,
            client_cert: None,
            client_key: None,
        };
        drop(rustls_backend::build_rustls_config(&native_cfg));

        let bad_key_cfg = TlsConfig {
            sslmode: SslMode::VerifyFull,
            root_cert: Some(pki.ca_path.clone()),
            client_cert: Some(pki.client_cert_path.clone()),
            client_key: Some(bad_key),
        };
        assert!(rustls_backend::build_rustls_config(&bad_key_cfg).is_err());

        // Mismatched client cert (CA cert) + client key -> with_client_auth_cert error
        let mismatch_cfg = TlsConfig {
            sslmode: SslMode::VerifyFull,
            root_cert: Some(pki.ca_path.clone()),
            client_cert: Some(pki.ca_path),
            client_key: Some(pki.client_key_path),
        };
        assert!(rustls_backend::build_rustls_config(&mismatch_cfg).is_err());
        Ok(())
    }

    #[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
    #[tokio::test]
    async fn test_rustls_tls12_require_and_verify_ca() -> TestResult<()> {
        let pki = generate_test_pki(vec!["localhost".to_string(), "127.0.0.1".to_string()])?;
        let provider = Arc::new(test_rustls::crypto::aws_lc_rs::default_provider());
        let cert = CertificateDer::from_pem_slice(pki.server_cert_pem.as_bytes())?;
        let key = PrivateKeyDer::from_pem_slice(pki.server_key_pem.as_bytes())?;
        let config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&test_rustls::version::TLS12])?
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)?;
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let (port, server) = spawn_mock_pg_server(Some(acceptor), 2).await?;

        let req_url = format!("postgres://postgres@127.0.0.1:{port}/db?sslmode=require");
        let req_cfg = TlsConfig::from_url(&Url::parse(&req_url)?)?;
        let c1 = rustls_backend::connect_rustls(
            &sanitize_libpq_url(&req_url, req_cfg.sslmode)?,
            &req_cfg,
        )
        .await?;
        drop(c1);

        let mut vca_url = Url::parse(&format!("postgres://postgres@localhost:{port}/db"))?;
        vca_url
            .query_pairs_mut()
            .append_pair("sslmode", "verify-ca")
            .append_pair("sslrootcert", &pki.ca_path.to_string_lossy());
        let vca_cfg = TlsConfig::from_url(&vca_url)?;
        let c2 = rustls_backend::connect_rustls(
            &sanitize_libpq_url(vca_url.as_str(), vca_cfg.sslmode)?,
            &vca_cfg,
        )
        .await?;
        drop(c2);
        drop(server.await);
        Ok(())
    }

    #[cfg(feature = "tls-native-tls")]
    #[tokio::test]
    async fn test_native_tls_handshake_modes_and_errors() -> TestResult<()> {
        let pki = generate_test_pki(vec!["localhost".to_string(), "127.0.0.1".to_string()])?;
        let acceptor = build_server_acceptor(&pki, false)?;
        let (port, server) = spawn_mock_pg_server(Some(acceptor), 3).await?;

        let url = format!("postgres://postgres@127.0.0.1:{port}/db?sslmode=require");
        let cfg = TlsConfig::from_url(&Url::parse(&url)?)?;
        let client =
            native_tls_backend::connect_native_tls(&sanitize_libpq_url(&url, cfg.sslmode)?, &cfg)
                .await?;
        drop(client);

        let mut vf_url = Url::parse(&format!("postgres://postgres@localhost:{port}/db"))?;
        vf_url
            .query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("sslrootcert", &pki.ca_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&vf_url)?;
        let client = native_tls_backend::connect_native_tls(
            &sanitize_libpq_url(vf_url.as_str(), cfg.sslmode)?,
            &cfg,
        )
        .await?;
        drop(client);

        let mut bad_url = Url::parse(&format!("postgres://postgres@localhost:{port}/db"))?;
        bad_url
            .query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("sslrootcert", &pki.other_ca_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&bad_url)?;
        assert!(
            native_tls_backend::connect_native_tls(
                &sanitize_libpq_url(bad_url.as_str(), cfg.sslmode)?,
                &cfg
            )
            .await
            .is_err()
        );
        drop(server.await);
        Ok(())
    }

    #[cfg(feature = "tls-native-tls")]
    #[test]
    fn test_native_tls_config_errors() -> TestResult<()> {
        let pki = generate_test_pki(vec!["localhost".to_string(), "127.0.0.1".to_string()])?;
        let dir = tempfile::tempdir()?;
        let empty = dir.path().join("empty.pem");
        std::fs::write(&empty, "")?;
        let unterminated = dir.path().join("unterm.pem");
        std::fs::write(&unterminated, "-----BEGIN CERTIFICATE-----\nAAAA")?;
        let non_utf8 = dir.path().join("non_utf8.pem");
        std::fs::write(&non_utf8, [0xffu8, 0xfe])?;
        let bad_pem = dir.path().join("bad_pem.pem");
        std::fs::write(
            &bad_pem,
            "-----BEGIN CERTIFICATE-----\n!!!\n-----END CERTIFICATE-----\n",
        )?;
        for bad_path in [
            dir.path().join("missing.pem"),
            empty,
            unterminated,
            non_utf8,
            bad_pem,
        ] {
            let bad_cfg = TlsConfig {
                sslmode: SslMode::VerifyFull,
                root_cert: Some(bad_path),
                client_cert: None,
                client_key: None,
            };
            assert!(native_tls_backend::build_native_tls_connector(&bad_cfg).is_err());
        }

        let vca_cfg = TlsConfig {
            sslmode: SslMode::VerifyCa,
            root_cert: Some(pki.ca_path.clone()),
            client_cert: None,
            client_key: None,
        };
        assert!(native_tls_backend::build_native_tls_connector(&vca_cfg).is_ok());
        assert!(build_server_acceptor(&pki, true).is_ok());

        // Valid and invalid client TLS identities with native-tls
        let valid_identity = TlsConfig {
            sslmode: SslMode::Require,
            root_cert: None,
            client_cert: Some(pki.client_cert_path.clone()),
            client_key: Some(pki.client_key_path.clone()),
        };
        drop(native_tls_backend::build_native_tls_connector(
            &valid_identity,
        ));
        let bad_key = dir.path().join("bad.key");
        std::fs::write(&bad_key, "not a key")?;
        let bad_identity = TlsConfig {
            sslmode: SslMode::Require,
            root_cert: None,
            client_cert: Some(pki.client_cert_path.clone()),
            client_key: Some(bad_key),
        };
        assert!(native_tls_backend::build_native_tls_connector(&bad_identity).is_err());

        // Missing client cert / key paths.
        let missing_cert = TlsConfig {
            sslmode: SslMode::Require,
            root_cert: None,
            client_cert: Some(dir.path().join("no_cert.pem")),
            client_key: Some(pki.client_key_path.clone()),
        };
        assert!(native_tls_backend::build_native_tls_connector(&missing_cert).is_err());

        let missing_key = TlsConfig {
            sslmode: SslMode::Require,
            root_cert: None,
            client_cert: Some(pki.client_cert_path),
            client_key: Some(dir.path().join("no_key.key")),
        };
        assert!(native_tls_backend::build_native_tls_connector(&missing_key).is_err());

        // sslmode=require and sslmode=prefer with an invalid/missing sslrootcert must fail
        for mode in [SslMode::Require, SslMode::Prefer] {
            let bad_root = TlsConfig {
                sslmode: mode,
                root_cert: Some(dir.path().join("missing_ca.pem")),
                client_cert: None,
                client_key: None,
            };
            assert!(native_tls_backend::build_native_tls_connector(&bad_root).is_err());
        }
        Ok(())
    }

    #[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
    #[tokio::test]
    async fn test_rustls_require_and_prefer_verify_sslrootcert() -> TestResult<()> {
        let pki = generate_test_pki(vec!["other.example.com".to_string()])?;
        let acceptor = build_server_acceptor(&pki, false)?;
        let (port, server) = spawn_mock_pg_server(Some(acceptor), 4).await?;

        // sslmode=require with matching sslrootcert verifies CA (ignoring hostname) and succeeds
        let mut ok_req = Url::parse(&format!("postgres://postgres@127.0.0.1:{port}/db"))?;
        ok_req
            .query_pairs_mut()
            .append_pair("sslmode", "require")
            .append_pair("sslrootcert", &pki.ca_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&ok_req)?;
        let client = rustls_backend::connect_rustls(
            &sanitize_libpq_url(ok_req.as_str(), cfg.sslmode)?,
            &cfg,
        )
        .await?;
        drop(client);

        // sslmode=require with wrong sslrootcert must reject the server certificate
        let mut bad_req = Url::parse(&format!("postgres://postgres@127.0.0.1:{port}/db"))?;
        bad_req
            .query_pairs_mut()
            .append_pair("sslmode", "require")
            .append_pair("sslrootcert", &pki.other_ca_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&bad_req)?;
        assert!(
            rustls_backend::connect_rustls(
                &sanitize_libpq_url(bad_req.as_str(), cfg.sslmode)?,
                &cfg
            )
            .await
            .is_err()
        );

        // sslmode=prefer with matching sslrootcert succeeds
        let mut ok_pref = Url::parse(&format!("postgres://postgres@127.0.0.1:{port}/db"))?;
        ok_pref
            .query_pairs_mut()
            .append_pair("sslmode", "prefer")
            .append_pair("sslrootcert", &pki.ca_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&ok_pref)?;
        let client = rustls_backend::connect_rustls(
            &sanitize_libpq_url(ok_pref.as_str(), cfg.sslmode)?,
            &cfg,
        )
        .await?;
        drop(client);

        // sslmode=prefer with wrong sslrootcert must reject the server certificate
        let mut bad_pref = Url::parse(&format!("postgres://postgres@127.0.0.1:{port}/db"))?;
        bad_pref
            .query_pairs_mut()
            .append_pair("sslmode", "prefer")
            .append_pair("sslrootcert", &pki.other_ca_path.to_string_lossy());
        let cfg = TlsConfig::from_url(&bad_pref)?;
        assert!(
            rustls_backend::connect_rustls(
                &sanitize_libpq_url(bad_pref.as_str(), cfg.sslmode)?,
                &cfg
            )
            .await
            .is_err()
        );

        drop(server.await);
        Ok(())
    }

    #[cfg(feature = "tls-native-tls")]
    #[tokio::test]
    async fn test_native_tls_require_and_prefer_verify_sslrootcert() -> TestResult<()> {
        let pki = generate_test_pki(vec!["other.example.com".to_string()])?;
        let acceptor = build_server_acceptor(&pki, false)?;
        let (port, server) = spawn_mock_pg_server(Some(acceptor), 4).await?;

        for mode in ["require", "prefer"] {
            let mut ok_url = Url::parse(&format!("postgres://postgres@127.0.0.1:{port}/db"))?;
            ok_url
                .query_pairs_mut()
                .append_pair("sslmode", mode)
                .append_pair("sslrootcert", &pki.ca_path.to_string_lossy());
            let cfg = TlsConfig::from_url(&ok_url)?;
            let client = native_tls_backend::connect_native_tls(
                &sanitize_libpq_url(ok_url.as_str(), cfg.sslmode)?,
                &cfg,
            )
            .await?;
            drop(client);

            let mut bad_url = Url::parse(&format!("postgres://postgres@127.0.0.1:{port}/db"))?;
            bad_url
                .query_pairs_mut()
                .append_pair("sslmode", mode)
                .append_pair("sslrootcert", &pki.other_ca_path.to_string_lossy());
            let cfg = TlsConfig::from_url(&bad_url)?;
            assert!(
                native_tls_backend::connect_native_tls(
                    &sanitize_libpq_url(bad_url.as_str(), cfg.sslmode)?,
                    &cfg
                )
                .await
                .is_err()
            );
        }

        drop(server.await);
        Ok(())
    }

    #[cfg(not(any(
        feature = "tls-rustls-aws-lc-rs",
        feature = "tls-rustls-ring",
        feature = "tls-native-tls"
    )))]
    #[tokio::test]
    async fn test_no_tls_feature_rejects_required_tls() -> Result<()> {
        let url = Url::parse("postgres://postgres@127.0.0.1:5432/db?sslmode=require")?;
        let cfg = TlsConfig::from_url(&url)?;
        assert!(matches!(
            connect_with_tls(url.as_str(), &cfg)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        Ok(())
    }
}
