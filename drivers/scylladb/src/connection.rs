use crate::config::{Config, SslMode};
use crate::convert::{cql_type_to_data_type, type_name, value_refs_to_cql};
use crate::results::ScyllaQueryResult;
use file_type::FileType;
use rsql_driver::{
    ColumnInfo, Error, Metadata, Result, ResultSchema, Statement, StatementCache,
    StatementMetadata, TypedConnection, TypedDriver, ValueRef,
};
#[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
use rustls::pki_types::pem::PemObject;
#[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
#[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
use rustls::{ClientConfig, RootCertStore};
use scylla::client::caching_session::CachingSession;
use scylla::client::client_routes::{ClientRoutesConfig, ClientRoutesProxy};
use scylla::client::pager::QueryPager;
use scylla::client::session::Session;
use scylla::client::session_builder::{ClientRoutesSessionBuilder, SessionBuilder};
use scylla::errors::{
    DbError, ExecutionError, NewSessionError, NextPageError, NextRowError, PagerExecutionError,
    PrepareError, RequestAttemptError, RequestError, UseKeyspaceError,
};
use scylla::statement::prepared::PreparedStatement;
use scylla::value::Row;
use std::future::Future;
#[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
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
    initial_keyspace: Option<String>,
    pub(crate) session: Option<CachingSession>,
    prepared_cache: StatementCache<(Option<Arc<str>>, String), PreparedStatement>,
    dirty: bool,
    session_corrupted: bool,
}

#[derive(Debug, Eq, PartialEq)]
enum KeyspaceResetAction<'a> {
    NoChange,
    Restore(&'a str, bool),
    UnrecoverableFromUnset,
}

fn keyspace_has_drifted(initial_keyspace: Option<&str>, current_keyspace: Option<&str>) -> bool {
    current_keyspace != initial_keyspace
}

fn plan_keyspace_reset<'a>(
    initial_keyspace: Option<&'a str>,
    current_keyspace: Option<&str>,
) -> KeyspaceResetAction<'a> {
    if !keyspace_has_drifted(initial_keyspace, current_keyspace) {
        return KeyspaceResetAction::NoChange;
    }
    match initial_keyspace {
        Some(initial) => {
            KeyspaceResetAction::Restore(initial, keyspace_needs_case_sensitivity(initial))
        }
        None => KeyspaceResetAction::UnrecoverableFromUnset,
    }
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
        let initial_keyspace = session
            .get_keyspace()
            .map(|ks| ks.as_str().to_string())
            .or(config.keyspace);
        Ok(Self {
            url: url.to_string(),
            initial_keyspace,
            session: Some(CachingSession::from(session, PREPARED_CACHE_CAPACITY)),
            prepared_cache: StatementCache::new(PREPARED_CACHE_CAPACITY),
            dirty: false,
            session_corrupted: false,
        })
    }

    fn has_keyspace_drift(&self) -> bool {
        self.session.as_ref().is_some_and(|session| {
            let current = session.get_session().get_keyspace();
            keyspace_has_drifted(
                self.initial_keyspace.as_deref(),
                current.as_ref().map(|ks| ks.as_str()),
            )
        })
    }

    pub(crate) fn session(&self) -> Result<&CachingSession> {
        self.session
            .as_ref()
            .ok_or_else(|| Error::connection("ScyllaDB connection is closed"))
    }

    async fn use_keyspace(
        &mut self,
        keyspace: &str,
        case_sensitive: bool,
        params: &[ValueRef<'_>],
    ) -> Result<u64> {
        if !params.is_empty() {
            return Err(Error::query("USE does not accept bound parameters"));
        }
        let previous = self
            .session()?
            .get_session()
            .get_keyspace()
            .map(|ks| ks.as_str().to_string());
        let result = self
            .session()?
            .get_session()
            .use_keyspace(keyspace, case_sensitive)
            .await;
        match result {
            Ok(()) => {
                self.prepared_cache.clear();
                Ok(0)
            }
            Err(error) => {
                // `scylla::Session::use_keyspace` mutates the session's target keyspace before
                // verifying it; attempt to restore the previous keyspace or mark the session
                // corrupted so pools evict it.
                let restored = if let Some(prev) = previous
                    && let Ok(session) = self.session()
                {
                    session
                        .get_session()
                        .use_keyspace(&prev, true)
                        .await
                        .is_ok()
                } else {
                    false
                };
                if !restored {
                    self.session_corrupted = true;
                }
                self.prepared_cache.clear();
                Err(map_use_keyspace_error(&error))
            }
        }
    }

    async fn prepare_statement(&mut self, sql: &str) -> Result<PreparedStatement> {
        let cache_key = {
            let session = self.session()?;
            let keyspace = session
                .get_session()
                .get_keyspace()
                .map(|ks| Arc::<str>::from(ks.as_str()));
            (keyspace, sql.to_string())
        };
        if let Some(prepared) = self.prepared_cache.get(&cache_key) {
            return Ok(prepared.clone());
        }
        let session = self.session()?;
        let prepared = session
            .get_session()
            .prepare(sql)
            .await
            .map_err(|error| map_prepare_error(&error))?;
        self.prepared_cache.insert(cache_key, prepared.clone());
        Ok(prepared)
    }

    async fn prepare_refs(
        &mut self,
        sql: &str,
        params: &[ValueRef<'_>],
    ) -> Result<(PreparedStatement, Vec<Option<scylla::value::CqlValue>>)> {
        let prepared = self.prepare_statement(sql).await?;
        let specs = prepared.get_variable_col_specs();
        let column_types = specs
            .iter()
            .map(scylla::frame::response::result::ColumnSpec::typ)
            .collect::<Vec<_>>();
        let values = value_refs_to_cql(params, &column_types)?;
        Ok((prepared, values))
    }

    async fn execute_prepared_cql(&mut self, sql: &str, params: &[ValueRef<'_>]) -> Result<u64> {
        let (prepared, values) = self.prepare_refs(sql, params).await?;
        let session = self.session()?;
        session
            .get_session()
            .execute_unpaged(&prepared, &values)
            .await
            .map_err(|error| map_execution_error(&error))?;
        Ok(0)
    }

    async fn query_prepared_cql(
        &mut self,
        sql: &str,
        params: &[ValueRef<'_>],
    ) -> Result<ScyllaQueryResult> {
        let (prepared, values) = self.prepare_refs(sql, params).await?;
        let session = self.session()?;
        let pager = session.get_session().execute_iter(prepared, &values).await;
        Self::pager_to_result(pager)
    }

    fn pager_to_result(
        pager: std::result::Result<QueryPager, PagerExecutionError>,
    ) -> Result<ScyllaQueryResult> {
        let pager = pager.map_err(|error| map_pager_execution_error(&error))?;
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
        let stream = pager.rows_stream::<Row>().map_err(Error::decode_from)?;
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
            return self.use_keyspace(&keyspace, case_sensitive, params).await;
        }

        let is_ddl = classify_cql(sql) == StatementMetadata::DDL;
        if params.is_empty() {
            let session = self.session()?;
            session
                .get_session()
                .query_unpaged(sql, ())
                .await
                .map_err(|error| map_execution_error(&error))?;
            if is_ddl {
                self.prepared_cache.clear();
            }
            Ok(0)
        } else {
            let rows = self.execute_prepared_cql(sql, params).await?;
            if is_ddl {
                self.prepared_cache.clear();
            }
            Ok(rows)
        }
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        if let Some((keyspace, case_sensitive)) = parse_use_keyspace(sql) {
            let _ = self.use_keyspace(&keyspace, case_sensitive, params).await?;
            return Ok(ScyllaQueryResult::empty());
        }

        let is_ddl = classify_cql(sql) == StatementMetadata::DDL;
        let res = if params.is_empty() {
            let session = self.session()?;
            let pager = session.get_session().query_iter(sql, ()).await;
            Self::pager_to_result(pager)
        } else {
            self.query_prepared_cql(sql, params).await
        };
        if is_ddl {
            self.prepared_cache.clear();
        }
        res
    }

    async fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> Result<Statement>
    where
        'c: 'p,
    {
        let prepared = self.prepare_statement(sql).await?;
        let col_specs = prepared.get_current_result_set_col_specs();
        let columns: Vec<ColumnInfo> = col_specs
            .get()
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
        drop(col_specs);
        Ok(Statement::new(sql, ResultSchema::new(columns)))
    }

    async fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        'c: 'p,
    {
        let sql = stmt.effective_sql();
        if let Some((keyspace, case_sensitive)) = parse_use_keyspace(sql) {
            return self.use_keyspace(&keyspace, case_sensitive, params).await;
        }
        let is_ddl = classify_cql(sql) == StatementMetadata::DDL;
        let rows = self.execute_prepared_cql(sql, params).await?;
        if is_ddl {
            self.prepared_cache.clear();
        }
        Ok(rows)
    }

    async fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let sql = stmt.effective_sql();
        if let Some((keyspace, case_sensitive)) = parse_use_keyspace(sql) {
            let _ = self.use_keyspace(&keyspace, case_sensitive, params).await?;
            return Ok(ScyllaQueryResult::empty());
        }
        let is_ddl = classify_cql(sql) == StatementMetadata::DDL;
        let res = self.query_prepared_cql(sql, params).await;
        if is_ddl {
            self.prepared_cache.clear();
        }
        res
    }

    fn is_dirty(&self) -> bool {
        self.dirty || self.session_corrupted || self.session.is_none() || self.has_keyspace_drift()
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    async fn reset(&mut self) -> Result<()> {
        self.prepared_cache.clear();
        if self.session_corrupted {
            return Err(Error::connection(
                "ScyllaDB connection session state is corrupted and cannot be reused",
            ));
        }
        let current_keyspace = self
            .session()?
            .get_session()
            .get_keyspace()
            .map(|ks| ks.as_str().to_string());
        let initial_keyspace = self.initial_keyspace.clone();
        match plan_keyspace_reset(initial_keyspace.as_deref(), current_keyspace.as_deref()) {
            KeyspaceResetAction::NoChange => {}
            KeyspaceResetAction::Restore(initial, case_sensitive) => {
                if let Err(error) = self
                    .session()?
                    .get_session()
                    .use_keyspace(initial, case_sensitive)
                    .await
                {
                    self.session_corrupted = true;
                    return Err(map_use_keyspace_error(&error));
                }
            }
            KeyspaceResetAction::UnrecoverableFromUnset => {
                // CQL has no statement to clear an active session keyspace back to unset;
                // mark the session corrupted so pools evict it rather than leaking keyspace state.
                self.session_corrupted = true;
                return Err(Error::connection(
                    "ScyllaDB connection keyspace was changed from unset and cannot be reset",
                ));
            }
        }
        self.session()?
            .get_session()
            .query_unpaged("SELECT key FROM system.local", ())
            .await
            .map_err(|error| map_execution_error(&error))?;
        self.dirty = false;
        Ok(())
    }

    async fn is_healthy(&mut self) -> bool {
        if self.session_corrupted {
            return false;
        }
        let Some(session) = &self.session else {
            return false;
        };
        session
            .get_session()
            .query_unpaged("SELECT key FROM system.local", ())
            .await
            .is_ok()
    }

    fn close(&mut self) -> impl Future<Output = Result<()>> + Send {
        self.prepared_cache.clear();
        drop(self.session.take());
        std::future::ready(Ok(()))
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = crate::metadata::get_metadata(self).await?;
        Ok(Arc::new(metadata))
    }

    fn parse_sql(&self, sql: &str) -> StatementMetadata {
        classify_cql(sql)
    }
}

pub(crate) fn map_db_error(db_err: &DbError, reason: &str) -> Error {
    let (code, retryable) = match db_err {
        DbError::Overloaded => ("OVERLOADED", true),
        DbError::IsBootstrapping => ("IS_BOOTSTRAPPING", true),
        DbError::Unavailable { .. } => ("UNAVAILABLE", true),
        DbError::WriteTimeout { .. } => ("WRITE_TIMEOUT", true),
        DbError::ReadTimeout { .. } => ("READ_TIMEOUT", true),
        DbError::RateLimitReached { .. } => ("RATE_LIMIT_REACHED", true),
        DbError::ServerError => ("SERVER_ERROR", false),
        DbError::ProtocolError => ("PROTOCOL_ERROR", false),
        DbError::AuthenticationError => ("AUTHENTICATION_ERROR", false),
        DbError::TruncateError => ("TRUNCATE_ERROR", false),
        DbError::ReadFailure { .. } => ("READ_FAILURE", false),
        DbError::FunctionFailure { .. } => ("FUNCTION_FAILURE", false),
        DbError::WriteFailure { .. } => ("WRITE_FAILURE", false),
        DbError::SyntaxError => ("SYNTAX_ERROR", false),
        DbError::Unauthorized => ("UNAUTHORIZED", false),
        DbError::Invalid => ("INVALID", false),
        DbError::ConfigError => ("CONFIG_ERROR", false),
        DbError::AlreadyExists { .. } => ("ALREADY_EXISTS", false),
        DbError::Unprepared { .. } => ("UNPREPARED", false),
        _ => ("DB_ERROR", false),
    };
    let message = if reason.is_empty() {
        db_err.to_string()
    } else {
        format!("{db_err}: {reason}")
    };
    Error::query_with_state(message, Some(code.to_string()), retryable)
}

pub(crate) fn map_request_attempt_error(error: &RequestAttemptError) -> Error {
    match error {
        RequestAttemptError::DbError(db_err, reason) => map_db_error(db_err, reason),
        RequestAttemptError::BrokenConnectionError(_)
        | RequestAttemptError::UnableToAllocStreamId => Error::connection(error.to_string()),
        RequestAttemptError::SerializationError(_)
        | RequestAttemptError::CqlResultParseError(_)
        | RequestAttemptError::CqlErrorParseError(_)
        | RequestAttemptError::BodyExtensionsParseError(_) => Error::decode(error.to_string()),
        _ => Error::io(error.to_string()),
    }
}

pub(crate) fn map_request_error(error: &RequestError) -> Error {
    match error {
        RequestError::LastAttemptError(attempt) => map_request_attempt_error(attempt),
        _ => Error::connection(error.to_string()),
    }
}

pub(crate) fn map_prepare_error(error: &PrepareError) -> Error {
    match error {
        PrepareError::AllAttemptsFailed { first_attempt } => {
            map_request_attempt_error(first_attempt)
        }
        PrepareError::ConnectionPoolError(_) => Error::connection(error.to_string()),
        _ => Error::io(error.to_string()),
    }
}

pub(crate) fn map_use_keyspace_error(error: &UseKeyspaceError) -> Error {
    match error {
        UseKeyspaceError::RequestError(attempt) => map_request_attempt_error(attempt),
        UseKeyspaceError::RequestTimeout(_) => Error::connection(error.to_string()),
        _ => Error::query(error.to_string()),
    }
}

pub(crate) fn map_execution_error(error: &ExecutionError) -> Error {
    match error {
        ExecutionError::LastAttemptError(attempt) => map_request_attempt_error(attempt),
        ExecutionError::PrepareError(prep) => map_prepare_error(prep),
        ExecutionError::UseKeyspaceError(uk) => map_use_keyspace_error(uk),
        ExecutionError::ConnectionPoolError(_)
        | ExecutionError::EmptyPlan
        | ExecutionError::RequestTimeout(_) => Error::connection(error.to_string()),
        ExecutionError::BadQuery(_) => Error::query(error.to_string()),
        _ => Error::io(error.to_string()),
    }
}

pub(crate) fn map_next_page_error(error: &NextPageError) -> Error {
    match error {
        NextPageError::RequestFailure(req) => map_request_error(req),
        _ => Error::decode(error.to_string()),
    }
}

pub(crate) fn map_pager_execution_error(error: &PagerExecutionError) -> Error {
    match error {
        PagerExecutionError::PrepareError(prep) => map_prepare_error(prep),
        PagerExecutionError::NextPageError(next) => map_next_page_error(next),
        PagerExecutionError::UseKeyspaceError(uk) => map_use_keyspace_error(uk),
        PagerExecutionError::SerializationError(_) => Error::decode(error.to_string()),
        _ => Error::io(error.to_string()),
    }
}

pub(crate) fn map_next_row_error(error: &NextRowError) -> Error {
    match error {
        NextRowError::NextPageError(page) => map_next_page_error(page),
        _ => Error::decode(error.to_string()),
    }
}

pub(crate) fn map_new_session_error(error: &NewSessionError) -> Error {
    match error {
        NewSessionError::UseKeyspaceError(uk) => map_use_keyspace_error(uk),
        NewSessionError::IllegalConfig(_) => Error::invalid_url(error.to_string()),
        _ => Error::connection(error.to_string()),
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("url", &rsql_driver::redact_url(&self.url))
            .field("dirty", &self.dirty)
            .field("session_corrupted", &self.session_corrupted)
            .field("session", &"<ScyllaDB session>")
            .finish_non_exhaustive()
    }
}

fn client_routes(ids: &[String]) -> Result<ClientRoutesConfig> {
    let proxies = ids
        .iter()
        .cloned()
        .map(ClientRoutesProxy::new_with_connection_id)
        .collect();
    ClientRoutesConfig::new(proxies).map_err(|error| Error::invalid_url(error.to_string()))
}

fn is_cql_reserved_keyword(ident: &str) -> bool {
    matches!(
        ident,
        "add"
            | "allow"
            | "alter"
            | "and"
            | "any"
            | "apply"
            | "asc"
            | "authorize"
            | "batch"
            | "begin"
            | "by"
            | "columnfamily"
            | "create"
            | "delete"
            | "desc"
            | "describe"
            | "distinct"
            | "drop"
            | "entries"
            | "execute"
            | "exists"
            | "from"
            | "full"
            | "grant"
            | "group"
            | "if"
            | "in"
            | "index"
            | "infinity"
            | "insert"
            | "into"
            | "is"
            | "key"
            | "keyspace"
            | "limit"
            | "materialized"
            | "modify"
            | "nan"
            | "norecursive"
            | "not"
            | "null"
            | "of"
            | "on"
            | "or"
            | "order"
            | "primary"
            | "rename"
            | "replace"
            | "revoke"
            | "schema"
            | "select"
            | "set"
            | "table"
            | "to"
            | "token"
            | "truncate"
            | "unlogged"
            | "unset"
            | "update"
            | "use"
            | "using"
            | "view"
            | "where"
            | "with"
    )
}

fn keyspace_needs_case_sensitivity(keyspace: &str) -> bool {
    let mut bytes = keyspace.bytes();
    let Some(first) = bytes.next() else {
        return true;
    };
    if !first.is_ascii_lowercase() {
        return true;
    }
    if !bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_') {
        return true;
    }
    is_cql_reserved_keyword(keyspace)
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
            builder = builder.use_keyspace(keyspace, keyspace_needs_case_sensitivity(keyspace));
        }
        if config.ssl_mode == SslMode::VerifyFull {
            #[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
            {
                let cfg = config.clone();
                let tls_config = tokio::task::spawn_blocking(move || build_tls_config(&cfg))
                    .await
                    .map_err(|error| {
                        Error::io(format!("TLS configuration task failed: {error}"))
                    })??;
                builder = builder.tls_context(Some(tls_config));
            }
            #[cfg(not(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring")))]
            {
                return Err(Error::connection(
                    "TLS requested (sslmode=verify-full) but rsql_driver_scylladb was compiled without a TLS feature; enable tls-native-tls, tls-rustls-aws-lc-rs, or tls-rustls-ring",
                ));
            }
        }
        Box::pin(builder.build())
            .await
            .map_err(|error| map_new_session_error(&error))
    } else {
        let routes = client_routes(&config.client_routes)?;
        let mut builder = ClientRoutesSessionBuilder::new(routes).known_nodes(&config.nodes);
        if let (Some(username), Some(password)) = (&config.username, &config.password) {
            builder = builder.user(username, password);
        }
        if let Some(datacenter) = &config.datacenter {
            builder = builder.prefer_datacenter(datacenter.clone());
        }
        if let Some(keyspace) = &config.keyspace {
            builder = builder.use_keyspace(keyspace, keyspace_needs_case_sensitivity(keyspace));
        }
        Box::pin(builder.build())
            .await
            .map_err(|error| map_new_session_error(&error))
    }
}

#[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
fn native_certificates(
    native: rustls_native_certs::CertificateResult,
) -> Result<Vec<CertificateDer<'static>>> {
    if native.certs.is_empty() {
        return Err(Error::io(format!(
            "no native root certificates could be loaded: {:?}",
            native.errors
        )));
    }
    Ok(native.certs)
}

#[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
fn build_tls_config(config: &Config) -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    let certificates = if let Some(ca_file) = &config.ssl_ca {
        load_certificates(ca_file)?
    } else {
        native_certificates(rustls_native_certs::load_native_certs())?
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
        .map_err(Error::io_from)?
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
                .map_err(Error::io_from)?
        } else {
            builder.with_no_client_auth()
        };
    Ok(Arc::new(client_config))
}

#[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
fn load_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    CertificateDer::pem_file_iter(path)
        .map_err(|error| {
            Error::io(format!(
                "failed to load certificates from {}: {error}",
                path.display()
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(Error::io_from)
}

#[cfg(feature = "tls-rustls-aws-lc-rs")]
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::aws_lc_rs::default_provider()
}

#[cfg(all(not(feature = "tls-rustls-aws-lc-rs"), feature = "tls-rustls-ring"))]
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
        .find(|character: char| !character.is_ascii_alphanumeric() && character != '_')
        .unwrap_or(remaining.len());
    remaining
        .get(..end)
        .filter(|word| !word.is_empty() && word.bytes().all(|b| b.is_ascii_alphabetic()))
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

fn is_valid_cql_unquoted_identifier(ident: &str) -> bool {
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic() && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn strip_trailing_cql_comments_and_semicolons(mut rest: &str) -> Option<&str> {
    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return Some("");
        }
        if let Some(after) = rest.strip_prefix(';') {
            rest = after;
        } else if rest.starts_with("--") || rest.starts_with("//") {
            if let Some((_, next_line)) = rest.split_once('\n') {
                rest = next_line;
            } else {
                return Some("");
            }
        } else {
            let comment = rest.strip_prefix("/*")?;
            let (_, after) = comment.split_once("*/")?;
            rest = after;
        }
    }
}

fn parse_use_keyspace(sql: &str) -> Option<(String, bool)> {
    let remaining = strip_leading_comments(sql)?;
    if first_keyword(remaining).as_deref() != Some("USE") {
        return None;
    }
    let after_use = remaining.get(3..)?.trim_start();
    if let Some(rest) = after_use.strip_prefix('"') {
        let mut unescaped = String::new();
        let bytes = rest.as_bytes();
        let mut idx = 0usize;
        let mut close_end = None;
        while let Some(&b) = bytes.get(idx) {
            if b == b'"' {
                if bytes.get(idx + 1) == Some(&b'"') {
                    unescaped.push('"');
                    idx += 2;
                    continue;
                }
                close_end = Some(idx + 1);
                break;
            }
            let ch = rest.get(idx..)?.chars().next()?;
            unescaped.push(ch);
            idx += ch.len_utf8();
        }
        let end = close_end?;
        if unescaped.is_empty() {
            return None;
        }
        let trailing = rest.get(end..)?;
        strip_trailing_cql_comments_and_semicolons(trailing)?;
        Some((unescaped, true))
    } else {
        let end = after_use
            .find(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
            .unwrap_or(after_use.len());
        let ident = after_use.get(..end)?;
        if !is_valid_cql_unquoted_identifier(ident) {
            return None;
        }
        let trailing = after_use.get(end..)?;
        strip_trailing_cql_comments_and_semicolons(trailing)?;
        Some((ident.to_ascii_lowercase(), false))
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
            parse_use_keyspace("USE MyKeyspace -- trailing comment"),
            Some(("mykeyspace".to_string(), false))
        );
        assert_eq!(
            parse_use_keyspace("USE \"Analytics\" /* comment */ ;"),
            Some(("Analytics".to_string(), true))
        );
        assert_eq!(
            parse_use_keyspace("/* USE ignored */ USE analytics"),
            Some(("analytics".to_string(), false))
        );
        assert_eq!(parse_use_keyspace("USE1 analytics"), None);
        assert_eq!(parse_use_keyspace("USE_FOO analytics"), None);
        assert_eq!(parse_use_keyspace("USE bad extra"), None);
        assert!(matches!(
            classify_cql("USE1 foo"),
            StatementMetadata::Unknown
        ));
        assert!(matches!(
            classify_cql("USE_FOO bar"),
            StatementMetadata::Unknown
        ));
    }

    #[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
    #[test]
    fn rejects_invalid_tls_files() -> Result<()> {
        let config =
            Config::from_url("scylladb://localhost?sslmode=verify-full&ssl_ca=missing.pem")?;
        assert!(build_tls_config(&config).is_err());
        Ok(())
    }

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
    #[test]
    fn loads_tls_and_mtls_pem_files() -> TestResult {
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

    #[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
    #[test]
    fn test_tls_config_edge_cases() -> TestResult {
        assert!(native_certificates(rustls_native_certs::CertificateResult::default()).is_err());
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
    async fn test_build_session_and_driver_connect_offline_errors() -> TestResult {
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
        // (or failing closed when compiled without TLS features).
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
        let tls_result = Connection::new(url.as_str()).await;
        assert!(tls_result.is_err());
        #[cfg(not(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring")))]
        assert!(
            tls_result
                .expect_err("TLS without feature must fail")
                .to_string()
                .contains("compiled without a TLS feature")
        );

        // Client routes builder with user, password, datacenter, keyspace hitting refused port
        let route_url =
            "scylladb://user:pass@127.0.0.1:1/ks?datacenter=dc1&client_route=127.0.0.1:1";
        assert!(Connection::new(route_url).await.is_err());
        assert!(
            Connection::new("scylladb://127.0.0.1:1?client_route=127.0.0.1:1")
                .await
                .is_err()
        );
        let bad_route_url = "scylladb://user:pass@127.0.0.1:1/ks?datacenter=dc1&client_route=bad";
        assert!(Connection::new(bad_route_url).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_closed_connection_lifecycle_and_errors() -> Result<()> {
        let mut conn = Connection {
            url: "scylladb://localhost:9042/ks".to_string(),
            initial_keyspace: Some("ks".to_string()),
            session: None,
            prepared_cache: StatementCache::new(PREPARED_CACHE_CAPACITY),
            dirty: false,
            session_corrupted: false,
        };
        assert_eq!(conn.url(), "scylladb://localhost:9042/ks");
        assert!(format!("{conn:?}").contains("Connection"));
        assert!(!conn.is_healthy().await);
        conn.close().await?;

        let stmt = Statement::new("SELECT * FROM ks.t WHERE id = ?", ResultSchema::empty());
        assert!(matches!(
            conn.prepare("SELECT 1").await.map_err(Error::into_kind),
            Err(rsql_driver::ErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.execute_refs("INSERT INTO t (id) VALUES (1)", &[])
                .await
                .map_err(Error::into_kind),
            Err(rsql_driver::ErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.query_refs("SELECT 1", &[])
                .await
                .map_err(Error::into_kind),
            Err(rsql_driver::ErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.execute_prepared_refs(&stmt, &[])
                .await
                .map_err(Error::into_kind),
            Err(rsql_driver::ErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.query_prepared_refs(&stmt, &[])
                .await
                .map_err(Error::into_kind),
            Err(rsql_driver::ErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.metadata().await.map_err(Error::into_kind),
            Err(rsql_driver::ErrorKind::Connection(_))
        ));
        Ok(())
    }

    #[test]
    fn test_map_scylla_db_errors() {
        use scylla::errors::{OperationType, WriteType};
        use scylla::statement::Consistency;

        let retryable_cases = [
            (DbError::Overloaded, "OVERLOADED"),
            (DbError::IsBootstrapping, "IS_BOOTSTRAPPING"),
            (
                DbError::Unavailable {
                    consistency: Consistency::Quorum,
                    required: 2,
                    alive: 1,
                },
                "UNAVAILABLE",
            ),
            (
                DbError::WriteTimeout {
                    consistency: Consistency::Quorum,
                    received: 1,
                    required: 2,
                    write_type: WriteType::Simple,
                },
                "WRITE_TIMEOUT",
            ),
            (
                DbError::ReadTimeout {
                    consistency: Consistency::Quorum,
                    received: 1,
                    required: 2,
                    data_present: false,
                },
                "READ_TIMEOUT",
            ),
            (
                DbError::RateLimitReached {
                    op_type: OperationType::Write,
                    rejected_by_coordinator: true,
                },
                "RATE_LIMIT_REACHED",
            ),
        ];
        for (db_err, expected_code) in retryable_cases {
            let mapped = map_db_error(&db_err, "transient detail");
            assert!(
                mapped.is_retryable(),
                "expected retryable for {expected_code}"
            );
            assert_eq!(mapped.sqlstate(), Some(expected_code));
            assert!(mapped.to_string().contains("transient detail"));
        }
    }

    #[test]
    fn test_map_scylla_non_retryable_db_errors() {
        use scylla::errors::WriteType;
        use scylla::statement::Consistency;

        let non_retryable_cases = [
            (DbError::ServerError, "SERVER_ERROR"),
            (DbError::ProtocolError, "PROTOCOL_ERROR"),
            (DbError::AuthenticationError, "AUTHENTICATION_ERROR"),
            (DbError::TruncateError, "TRUNCATE_ERROR"),
            (DbError::SyntaxError, "SYNTAX_ERROR"),
            (DbError::Unauthorized, "UNAUTHORIZED"),
            (DbError::Invalid, "INVALID"),
            (DbError::ConfigError, "CONFIG_ERROR"),
            (
                DbError::AlreadyExists {
                    keyspace: "ks".to_string(),
                    table: "t".to_string(),
                },
                "ALREADY_EXISTS",
            ),
            (
                DbError::Unprepared {
                    statement_id: vec![1].into(),
                },
                "UNPREPARED",
            ),
            (
                DbError::FunctionFailure {
                    keyspace: "ks".to_string(),
                    function: "f".to_string(),
                    arg_types: vec![],
                },
                "FUNCTION_FAILURE",
            ),
            (
                DbError::ReadFailure {
                    consistency: Consistency::One,
                    received: 0,
                    required: 1,
                    numfailures: 1,
                    data_present: false,
                },
                "READ_FAILURE",
            ),
            (
                DbError::WriteFailure {
                    consistency: Consistency::One,
                    received: 0,
                    required: 1,
                    numfailures: 1,
                    write_type: WriteType::Simple,
                },
                "WRITE_FAILURE",
            ),
            (DbError::Other(0x9999), "DB_ERROR"),
        ];
        for (db_err, expected_code) in non_retryable_cases {
            let mapped = map_db_error(&db_err, "");
            assert!(
                !mapped.is_retryable(),
                "expected non-retryable for {expected_code}"
            );
            assert_eq!(mapped.sqlstate(), Some(expected_code));
        }
    }

    #[test]
    fn test_map_scylla_wrapper_errors() {
        use rsql_driver::ErrorKind;
        use scylla::errors::{BadKeyspaceName, ConnectionPoolError};
        use scylla::serialize::SerializationError;
        use std::time::Duration;

        let attempt_db = RequestAttemptError::DbError(DbError::SyntaxError, "bad cql".to_string());
        assert_eq!(
            map_request_attempt_error(&attempt_db).sqlstate(),
            Some("SYNTAX_ERROR")
        );
        assert!(matches!(
            map_request_attempt_error(&RequestAttemptError::UnableToAllocStreamId).kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_request_attempt_error(&RequestAttemptError::SerializationError(
                SerializationError::new(std::io::Error::other("ser"))
            ))
            .kind(),
            ErrorKind::Decode(_)
        ));
        assert!(matches!(
            map_request_attempt_error(&RequestAttemptError::NonfinishedPagingState).kind(),
            ErrorKind::IoError(_)
        ));
        assert!(matches!(
            map_request_error(&RequestError::EmptyPlan).kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_request_error(&RequestError::RequestTimeout(Duration::from_secs(1))).kind(),
            ErrorKind::Connection(_)
        ));
        assert_eq!(
            map_prepare_error(&PrepareError::AllAttemptsFailed {
                first_attempt: attempt_db
            })
            .sqlstate(),
            Some("SYNTAX_ERROR")
        );
        assert!(matches!(
            map_prepare_error(&PrepareError::ConnectionPoolError(
                ConnectionPoolError::Initializing
            ))
            .kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_prepare_error(&PrepareError::PreparedStatementIdsMismatch).kind(),
            ErrorKind::IoError(_)
        ));
        assert!(matches!(
            map_use_keyspace_error(&UseKeyspaceError::BadKeyspaceName(BadKeyspaceName::Empty))
                .kind(),
            ErrorKind::Query { .. }
        ));
        assert!(matches!(
            map_use_keyspace_error(&UseKeyspaceError::RequestError(
                RequestAttemptError::UnableToAllocStreamId
            ))
            .kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_use_keyspace_error(&UseKeyspaceError::RequestTimeout(Duration::from_secs(1)))
                .kind(),
            ErrorKind::Connection(_)
        ));
    }

    #[test]
    fn test_map_scylla_execution_errors() {
        use rsql_driver::ErrorKind;
        use scylla::errors::{BadKeyspaceName, BadQuery};

        assert!(matches!(
            map_execution_error(&ExecutionError::EmptyPlan).kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_execution_error(&ExecutionError::LastAttemptError(
                RequestAttemptError::UnableToAllocStreamId
            ))
            .kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_execution_error(&ExecutionError::PrepareError(
                PrepareError::PreparedStatementIdsMismatch
            ))
            .kind(),
            ErrorKind::IoError(_)
        ));
        assert!(matches!(
            map_execution_error(&ExecutionError::UseKeyspaceError(
                UseKeyspaceError::BadKeyspaceName(BadKeyspaceName::Empty)
            ))
            .kind(),
            ErrorKind::Query { .. }
        ));
        assert!(matches!(
            map_execution_error(&ExecutionError::BadQuery(BadQuery::ValuesTooLongForKey(
                1, 0
            )))
            .kind(),
            ErrorKind::Query { .. }
        ));
    }

    #[test]
    fn test_map_scylla_pager_and_session_errors() {
        use rsql_driver::ErrorKind;
        use scylla::errors::BadKeyspaceName;
        use scylla::serialize::SerializationError;
        use std::time::Duration;

        let attempt_db = RequestAttemptError::DbError(DbError::SyntaxError, "bad cql".to_string());
        assert!(matches!(
            map_next_page_error(&NextPageError::RequestFailure(RequestError::EmptyPlan)).kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_pager_execution_error(&PagerExecutionError::NextPageError(
                NextPageError::RequestFailure(RequestError::LastAttemptError(attempt_db))
            ))
            .sqlstate(),
            Some("SYNTAX_ERROR")
        ));
        assert!(matches!(
            map_pager_execution_error(&PagerExecutionError::PrepareError(
                PrepareError::PreparedStatementIdsMismatch
            ))
            .kind(),
            ErrorKind::IoError(_)
        ));
        assert!(matches!(
            map_pager_execution_error(&PagerExecutionError::UseKeyspaceError(
                UseKeyspaceError::RequestTimeout(Duration::from_secs(1))
            ))
            .kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_pager_execution_error(&PagerExecutionError::SerializationError(
                SerializationError::new(std::io::Error::other("ser"))
            ))
            .kind(),
            ErrorKind::Decode(_)
        ));
        assert!(matches!(
            map_next_row_error(&NextRowError::NextPageError(NextPageError::RequestFailure(
                RequestError::RequestTimeout(Duration::from_secs(2))
            )))
            .kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_new_session_error(&NewSessionError::EmptyKnownNodesList).kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_new_session_error(&NewSessionError::UseKeyspaceError(
                UseKeyspaceError::BadKeyspaceName(BadKeyspaceName::Empty)
            ))
            .kind(),
            ErrorKind::Query { .. }
        ));
        assert!(matches!(
            map_new_session_error(&NewSessionError::IllegalConfig("bad".into())).kind(),
            ErrorKind::InvalidUrl(_)
        ));
    }

    #[test]
    fn decoding_and_schema_agreement_failures_are_classified() {
        use rsql_driver::ErrorKind;
        use scylla::deserialize::{DeserializationError, TypeCheckError};
        use scylla::errors::SchemaAgreementError;
        let page =
            NextPageError::TypeCheckError(TypeCheckError::new(std::io::Error::other("page type")));
        let row = NextRowError::RowDeserializationError(DeserializationError::new(
            std::io::Error::other("row data"),
        ));
        assert!(matches!(
            map_next_page_error(&page).kind(),
            ErrorKind::Decode(_)
        ));
        assert!(matches!(
            map_next_row_error(&row).kind(),
            ErrorKind::Decode(_)
        ));
        let timeout = SchemaAgreementError::Timeout(std::time::Duration::from_secs(1));
        assert!(matches!(
            map_execution_error(&ExecutionError::SchemaAgreementError(timeout.clone())).kind(),
            ErrorKind::IoError(_)
        ));
        assert!(matches!(
            map_pager_execution_error(&PagerExecutionError::SchemaAgreementError(timeout)).kind(),
            ErrorKind::IoError(_)
        ));
    }

    #[test]
    fn empty_proxy_list_is_invalid() {
        assert!(client_routes(&[]).is_err());
    }

    #[tokio::test]
    async fn test_dirty_corrupted_and_keyspace_drift_state_transitions() {
        assert!(!keyspace_has_drifted(None, None));
        assert!(keyspace_has_drifted(None, Some("other_ks")));
        assert!(!keyspace_has_drifted(Some("ks"), Some("ks")));
        assert!(keyspace_has_drifted(Some("ks"), Some("other_ks")));
        assert!(keyspace_has_drifted(Some("ks"), None));
        assert!(keyspace_has_drifted(Some("MyKs"), Some("myks")));

        assert_eq!(
            plan_keyspace_reset(None, None),
            KeyspaceResetAction::NoChange
        );
        assert_eq!(
            plan_keyspace_reset(Some("ks"), Some("ks")),
            KeyspaceResetAction::NoChange
        );
        assert_eq!(
            plan_keyspace_reset(Some("ks"), Some("other_ks")),
            KeyspaceResetAction::Restore("ks", false)
        );
        assert_eq!(
            plan_keyspace_reset(Some("MyKs"), Some("other_ks")),
            KeyspaceResetAction::Restore("MyKs", true)
        );
        assert_eq!(
            plan_keyspace_reset(Some("select"), Some("other_ks")),
            KeyspaceResetAction::Restore("select", true)
        );
        assert_eq!(
            plan_keyspace_reset(None, Some("other_ks")),
            KeyspaceResetAction::UnrecoverableFromUnset
        );

        let mut conn = Connection {
            url: "scylladb://localhost:9042/ks".to_string(),
            initial_keyspace: Some("ks".to_string()),
            session: None,
            prepared_cache: StatementCache::new(PREPARED_CACHE_CAPACITY),
            dirty: false,
            session_corrupted: false,
        };
        // A closed connection (`session: None`) must always report `is_dirty() == true` so pools
        // run `reset()` and evict it rather than re-queuing a dead connection.
        assert!(!conn.dirty);
        assert!(!conn.session_corrupted);
        assert!(!conn.has_keyspace_drift());
        assert!(conn.is_dirty());
        assert!(!conn.is_healthy().await);

        // Recoverable `dirty` marks the connection dirty so pools call `reset()`, and `reset()`
        // does NOT short-circuit as corrupted — it proceeds to the session check (which reports
        // closed here because there is no live session).
        conn.mark_dirty();
        assert!(conn.dirty);
        assert!(conn.is_dirty());
        assert!(!conn.session_corrupted);
        let err = conn
            .reset()
            .await
            .expect_err("closed connection reset must fail");
        assert!(
            err.to_string().contains("closed"),
            "recoverable dirty should reach session restore/probe, got: {err}"
        );

        // Unrecoverable `session_corrupted` short-circuits both `is_dirty`, `is_healthy`, and
        // `reset()` before touching the session.
        conn.dirty = false;
        conn.session_corrupted = true;
        assert!(conn.is_dirty());
        assert!(!conn.is_healthy().await);
        let corrupted_err = conn
            .reset()
            .await
            .expect_err("corrupted connection reset must fail");
        assert!(
            corrupted_err.to_string().contains("corrupted"),
            "corrupted session must fail immediately, got: {corrupted_err}"
        );
    }
}
