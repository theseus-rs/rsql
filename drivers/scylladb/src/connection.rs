use crate::config::{Config, SslMode};
use crate::convert::{cql_type_to_data_type, type_name, value_refs_to_cql};
use crate::results::ScyllaQueryResult;
use file_type::FileType;
use rsql_driver::{
    ColumnInfo, Error, Metadata, Result, ResultSchema, StatementMetadata, TypedConnection,
    TypedDriver, ValueRef,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{ClientConfig, RootCertStore};
use scylla::client::caching_session::CachingSession;
use scylla::client::client_routes::{ClientRoutesConfig, ClientRoutesProxy};
use scylla::client::pager::QueryPager;
use scylla::client::session::Session;
use scylla::client::session_builder::{ClientRoutesSessionBuilder, SessionBuilder};
use scylla::statement::prepared::PreparedStatement;
use scylla::statement::unprepared::Statement;
use scylla::value::Row;
use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

const PREPARED_CACHE_CAPACITY: usize = 128;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "scylladb"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        Box::pin(Connection::new(url)).await
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

pub struct Connection {
    url: String,
    pub(crate) session: CachingSession,
}

impl Connection {
    /// Connect to `ScyllaDB` using an rsql `scylladb://` URL.
    ///
    /// # Errors
    /// Returns an error when the URL is invalid, TLS material cannot be loaded, or the cluster
    /// cannot be reached.
    pub async fn new(url: &str) -> Result<Self> {
        let config = Config::from_url(url)?;
        let session = Box::pin(build_session(&config)).await?;
        Ok(Self {
            url: url.to_string(),
            session: CachingSession::from(session, PREPARED_CACHE_CAPACITY),
        })
    }

    async fn prepare_refs(
        &self,
        sql: &str,
        params: &[ValueRef<'_>],
    ) -> Result<(PreparedStatement, Vec<Option<scylla::value::CqlValue>>)> {
        let cache_key = self.keyspace_cache_key(sql);
        let statement = Statement::new(cache_key.as_ref());
        let prepared = self
            .session
            .add_prepared_statement(&statement)
            .await
            .map_err(|error| Error::io(error.to_string()))?;
        let specs = prepared.get_variable_col_specs();
        let column_types = specs
            .iter()
            .map(scylla::frame::response::result::ColumnSpec::typ)
            .collect::<Vec<_>>();
        let values = value_refs_to_cql(params, &column_types)?;
        Ok((prepared, values))
    }

    fn keyspace_cache_key<'a>(&self, sql: &'a str) -> Cow<'a, str> {
        match self.session.get_session().get_keyspace() {
            Some(keyspace) => Cow::Owned(format!("/* rsql:keyspace={keyspace} */ {sql}")),
            None => Cow::Borrowed(sql),
        }
    }

    fn pager_to_result(pager: QueryPager) -> Result<ScyllaQueryResult> {
        let columns: Vec<ColumnInfo> = pager
            .column_specs()
            .iter()
            .map(|col| {
                ColumnInfo::with_type(
                    col.name(),
                    cql_type_to_data_type(col.typ()),
                    type_name(col.typ()),
                    None,
                )
            })
            .collect();
        let schema = ResultSchema::new(columns);
        let stream = pager
            .rows_stream::<Row>()
            .map_err(|error| Error::io(error.to_string()))?;
        Ok(ScyllaQueryResult::new(schema, stream))
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = ScyllaQueryResult;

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
        if let Some((keyspace, case_sensitive)) = parse_use_keyspace(sql) {
            if !params.is_empty() {
                return Err(Error::io(
                    "USE does not accept bound parameters".to_string(),
                ));
            }
            self.session
                .get_session()
                .use_keyspace(keyspace, case_sensitive)
                .await
                .map_err(|error| Error::io(error.to_string()))?;
            return Ok(0);
        }

        if params.is_empty() {
            self.session
                .get_session()
                .query_unpaged(sql, ())
                .await
                .map_err(|error| Error::io(error.to_string()))?;
        } else {
            let (prepared, values) = self.prepare_refs(sql, params).await?;
            self.session
                .get_session()
                .execute_unpaged(&prepared, &values)
                .await
                .map_err(|error| Error::io(error.to_string()))?;
        }
        Ok(0)
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let pager = if params.is_empty() {
            self.session
                .get_session()
                .query_iter(sql, ())
                .await
                .map_err(|error| Error::io(error.to_string()))?
        } else {
            let (prepared, values) = self.prepare_refs(sql, params).await?;
            self.session
                .get_session()
                .execute_iter(prepared, &values)
                .await
                .map_err(|error| Error::io(error.to_string()))?
        };
        Self::pager_to_result(pager)
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = crate::metadata::get_metadata(self).await?;
        Ok(Arc::new(metadata))
    }

    fn parse_sql(&self, sql: &str) -> StatementMetadata {
        classify_cql(sql)
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("url", &self.url)
            .field("session", &"<ScyllaDB session>")
            .finish()
    }
}

async fn build_session(config: &Config) -> Result<Session> {
    if config.client_routes.is_empty() {
        let mut builder = SessionBuilder::new().known_nodes(&config.nodes);
        if let (Some(username), Some(password)) = (&config.username, &config.password) {
            builder = builder.user(username, password);
        }
        if let Some(datacenter) = &config.datacenter {
            builder = builder.prefer_datacenter(datacenter.clone());
        }
        if let Some(keyspace) = &config.keyspace {
            builder = builder.use_keyspace(keyspace, false);
        }
        if config.ssl_mode == SslMode::VerifyFull {
            builder = builder.tls_context(Some(build_tls_config(config)?));
        }
        Box::pin(builder.build())
            .await
            .map_err(|error| Error::io(error.to_string()))
    } else {
        let proxies = config
            .client_routes
            .iter()
            .cloned()
            .map(ClientRoutesProxy::new_with_connection_id)
            .collect();
        let routes = ClientRoutesConfig::new(proxies)
            .map_err(|error| Error::invalid_url(error.to_string()))?;
        let mut builder = ClientRoutesSessionBuilder::new(routes).known_nodes(&config.nodes);
        if let (Some(username), Some(password)) = (&config.username, &config.password) {
            builder = builder.user(username, password);
        }
        if let Some(datacenter) = &config.datacenter {
            builder = builder.prefer_datacenter(datacenter.clone());
        }
        if let Some(keyspace) = &config.keyspace {
            builder = builder.use_keyspace(keyspace, false);
        }
        Box::pin(builder.build())
            .await
            .map_err(|error| Error::io(error.to_string()))
    }
}

fn build_tls_config(config: &Config) -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    let certificates = if let Some(ca_file) = &config.ssl_ca {
        load_certificates(ca_file)?
    } else {
        let native = rustls_native_certs::load_native_certs();
        if native.certs.is_empty() {
            return Err(Error::io(format!(
                "no native root certificates could be loaded: {:?}",
                native.errors
            )));
        }
        native.certs
    };
    let (valid, _) = roots.add_parsable_certificates(certificates);
    if valid == 0 {
        return Err(Error::io(
            "no valid root certificates were loaded".to_string(),
        ));
    }

    let provider = Arc::new(crypto_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| Error::io(error.to_string()))?
        .with_root_certificates(roots);
    let client_config =
        if let (Some(cert_file), Some(key_file)) = (&config.ssl_cert, &config.ssl_key) {
            let certificates = load_certificates(cert_file)?;
            if certificates.is_empty() {
                return Err(Error::io(format!(
                    "no client certificates found in {}",
                    cert_file.display()
                )));
            }
            let key = PrivateKeyDer::from_pem_file(key_file).map_err(|error| {
                Error::io(format!(
                    "failed to load private key from {}: {error}",
                    key_file.display()
                ))
            })?;
            builder
                .with_client_auth_cert(certificates, key)
                .map_err(|error| Error::io(error.to_string()))?
        } else {
            builder.with_no_client_auth()
        };
    Ok(Arc::new(client_config))
}

fn load_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    CertificateDer::pem_file_iter(path)
        .map_err(|error| {
            Error::io(format!(
                "failed to load certificates from {}: {error}",
                path.display()
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|error| Error::io(error.to_string()))
}

#[cfg(any(
    feature = "tls-native-tls",
    feature = "tls-rustls-aws-lc-rs",
    not(feature = "tls-rustls-ring")
))]
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

#[cfg(all(
    not(any(feature = "tls-native-tls", feature = "tls-rustls-aws-lc-rs")),
    feature = "tls-rustls-ring"
))]
#[expect(
    deprecated,
    reason = "tls-rustls-ring explicitly selects the ring crypto provider"
)]
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

pub(crate) fn classify_cql(sql: &str) -> StatementMetadata {
    match first_keyword(sql).as_deref() {
        Some("SELECT") => StatementMetadata::Query,
        Some("INSERT" | "UPDATE" | "DELETE" | "BEGIN" | "TRUNCATE") => StatementMetadata::DML,
        Some("CREATE" | "ALTER" | "DROP" | "USE") => StatementMetadata::DDL,
        _ => StatementMetadata::Unknown,
    }
}

fn first_keyword(sql: &str) -> Option<String> {
    let remaining = strip_leading_comments(sql)?;
    let end = remaining
        .find(|character: char| !character.is_ascii_alphabetic())
        .unwrap_or(remaining.len());
    remaining
        .get(..end)
        .filter(|word| !word.is_empty())
        .map(str::to_ascii_uppercase)
}

fn strip_leading_comments(sql: &str) -> Option<&str> {
    let mut remaining = sql.trim_start();
    loop {
        if remaining.starts_with("--") || remaining.starts_with("//") {
            remaining = remaining.split_once('\n')?.1.trim_start();
        } else if let Some(comment) = remaining.strip_prefix("/*") {
            remaining = comment.split_once("*/")?.1.trim_start();
        } else {
            break;
        }
    }
    Some(remaining)
}

fn parse_use_keyspace(sql: &str) -> Option<(String, bool)> {
    let remaining = strip_leading_comments(sql)?;
    let identifier = remaining
        .get(3..)
        .filter(|_| first_keyword(remaining).as_deref() == Some("USE"))?
        .trim()
        .trim_end_matches(';')
        .trim();
    if let Some(quoted) = identifier
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
    {
        Some((quoted.replace("\"\"", "\""), true))
    } else if identifier.is_empty() {
        None
    } else {
        Some((identifier.to_string(), false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_cql_statements() {
        assert!(matches!(
            classify_cql("SELECT * FROM t"),
            StatementMetadata::Query
        ));
        assert!(matches!(
            classify_cql("BEGIN BATCH"),
            StatementMetadata::DML
        ));
        assert!(matches!(classify_cql("TRUNCATE t"), StatementMetadata::DML));
        assert!(matches!(
            classify_cql("/* comment */ USE analytics"),
            StatementMetadata::DDL
        ));
        assert!(matches!(
            classify_cql("LIST USERS"),
            StatementMetadata::Unknown
        ));
    }

    #[test]
    fn parses_use_statements() {
        assert_eq!(
            parse_use_keyspace("USE analytics;"),
            Some(("analytics".to_string(), false))
        );
        assert_eq!(
            parse_use_keyspace("USE \"Analytics\""),
            Some(("Analytics".to_string(), true))
        );
        assert_eq!(
            parse_use_keyspace("/* USE ignored */ USE analytics"),
            Some(("analytics".to_string(), false))
        );
    }

    #[test]
    fn rejects_invalid_tls_files() -> Result<()> {
        let config =
            Config::from_url("scylladb://localhost?sslmode=verify-full&ssl_ca=missing.pem")?;
        assert!(build_tls_config(&config).is_err());
        Ok(())
    }

    #[test]
    fn loads_tls_and_mtls_pem_files() -> anyhow::Result<()> {
        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
        let directory = tempfile::tempdir()?;
        let certificate_file = directory.path().join("client.pem");
        let key_file = directory.path().join("client.key");
        std::fs::write(&certificate_file, cert.pem())?;
        std::fs::write(&key_file, signing_key.serialize_pem())?;

        let mut url = url::Url::parse("scylladb://localhost")?;
        url.query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("ssl_ca", &certificate_file.to_string_lossy())
            .append_pair("ssl_cert", &certificate_file.to_string_lossy())
            .append_pair("ssl_key", &key_file.to_string_lossy());
        let config = Config::from_url(url.as_str())?;
        let _tls = build_tls_config(&config)?;
        Ok(())
    }

    #[test]
    fn test_driver_cql_classification_and_use_edge_cases() {
        use rsql_driver::Driver as DynDriverTrait;

        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "scylladb");
        assert_eq!(DynDriverTrait::identifier(&driver), "scylladb");
        assert_eq!(format!("{driver:?}"), "Driver");
        let ft = FileType::from_bytes(b"hello");
        assert!(!TypedDriver::supports_file_type(&driver, ft));
        assert!(!DynDriverTrait::supports_file_type(&driver, ft));

        for (sql, expected) in [
            ("-- line comment\nSELECT 1", StatementMetadata::Query),
            (
                "-- line comment\n// slash comment\nSELECT 1",
                StatementMetadata::Query,
            ),
            (
                "// slash comment\nINSERT INTO t VALUES (1)",
                StatementMetadata::DML,
            ),
            ("UPDATE t SET a = 1", StatementMetadata::DML),
            ("DELETE FROM t", StatementMetadata::DML),
            ("CREATE TABLE t (a int)", StatementMetadata::DDL),
            ("ALTER TABLE t ADD b int", StatementMetadata::DDL),
            ("DROP TABLE t", StatementMetadata::DDL),
            ("/* unclosed comment", StatementMetadata::Unknown),
            ("-- only comment", StatementMetadata::Unknown),
            ("   ", StatementMetadata::Unknown),
        ] {
            assert_eq!(classify_cql(sql), expected, "sql: {sql}");
        }

        assert_eq!(parse_use_keyspace("USE"), None);
        assert_eq!(parse_use_keyspace("USE ;"), None);
        assert_eq!(parse_use_keyspace("SELECT 1"), None);
        assert_eq!(parse_use_keyspace("/* unclosed"), None);
        assert_eq!(
            parse_use_keyspace("USE \"My\"\"Ks\";"),
            Some(("My\"Ks".to_string(), true))
        );
    }

    #[test]
    fn test_tls_config_edge_cases() -> anyhow::Result<()> {
        // Native certs (no ssl_ca specified) + no client auth
        let native_cfg = Config::from_url("scylladb://localhost?sslmode=verify-full")?;
        drop(build_tls_config(&native_cfg));

        let dir = tempfile::tempdir()?;
        let empty_pem = dir.path().join("empty.pem");
        std::fs::write(&empty_pem, "")?;

        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
        let valid_cert = dir.path().join("cert.pem");
        let valid_key = dir.path().join("key.pem");
        std::fs::write(&valid_cert, cert.pem())?;
        std::fs::write(&valid_key, signing_key.serialize_pem())?;

        // Valid CA without client auth
        let mut url = url::Url::parse("scylladb://localhost")?;
        url.query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("ssl_ca", &valid_cert.to_string_lossy());
        assert!(build_tls_config(&Config::from_url(url.as_str())?).is_ok());

        // Empty CA file -> no valid root certificates
        let mut url = url::Url::parse("scylladb://localhost")?;
        url.query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("ssl_ca", &empty_pem.to_string_lossy());
        assert!(build_tls_config(&Config::from_url(url.as_str())?).is_err());

        // Empty client cert file
        let mut url = url::Url::parse("scylladb://localhost")?;
        url.query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("ssl_ca", &valid_cert.to_string_lossy())
            .append_pair("ssl_cert", &empty_pem.to_string_lossy())
            .append_pair("ssl_key", &valid_key.to_string_lossy());
        assert!(build_tls_config(&Config::from_url(url.as_str())?).is_err());

        // Invalid client key file
        let mut url = url::Url::parse("scylladb://localhost")?;
        url.query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("ssl_ca", &valid_cert.to_string_lossy())
            .append_pair("ssl_cert", &valid_cert.to_string_lossy())
            .append_pair("ssl_key", &empty_pem.to_string_lossy());
        assert!(build_tls_config(&Config::from_url(url.as_str())?).is_err());

        // Mismatched key for cert
        let other = rcgen::generate_simple_self_signed(vec!["other".to_string()])?;
        let other_key = dir.path().join("other.key");
        std::fs::write(&other_key, other.signing_key.serialize_pem())?;
        let mut url = url::Url::parse("scylladb://localhost")?;
        url.query_pairs_mut()
            .append_pair("sslmode", "verify-full")
            .append_pair("ssl_ca", &valid_cert.to_string_lossy())
            .append_pair("ssl_cert", &valid_cert.to_string_lossy())
            .append_pair("ssl_key", &other_key.to_string_lossy());
        assert!(build_tls_config(&Config::from_url(url.as_str())?).is_err());

        Ok(())
    }

    #[tokio::test]
    async fn test_build_session_and_driver_connect_offline_errors() -> anyhow::Result<()> {
        use rsql_driver::Driver as DynDriverTrait;

        let driver = Driver;
        assert!(TypedDriver::connect(&driver, "not a url").await.is_err());
        assert!(DynDriverTrait::connect(&driver, "not a url").await.is_err());

        // Standard builder without TLS hitting refused port
        assert!(
            Connection::new("scylladb://user:pass@127.0.0.1:1/ks?datacenter=dc1")
                .await
                .is_err()
        );

        // Standard builder with user, password, datacenter, keyspace, and TLS hitting refused port
        let rcgen::CertifiedKey { cert, .. } =
            rcgen::generate_simple_self_signed(vec!["localhost".to_string()])?;
        let dir = tempfile::tempdir()?;
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, cert.pem())?;
        let mut url = url::Url::parse("scylladb://user:pass@127.0.0.1:1/ks")?;
        url.query_pairs_mut()
            .append_pair("datacenter", "dc1")
            .append_pair("sslmode", "verify-full")
            .append_pair("ssl_ca", &ca.to_string_lossy());
        assert!(Connection::new(url.as_str()).await.is_err());

        // Client routes builder with user, password, datacenter, keyspace hitting refused port
        let route_url =
            "scylladb://user:pass@127.0.0.1:1/ks?datacenter=dc1&client_route=127.0.0.1:1";
        assert!(Connection::new(route_url).await.is_err());
        let bad_route_url = "scylladb://user:pass@127.0.0.1:1/ks?datacenter=dc1&client_route=bad";
        assert!(Connection::new(bad_route_url).await.is_err());
        Ok(())
    }
}
