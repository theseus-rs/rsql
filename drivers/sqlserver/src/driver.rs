use crate::metadata;
use crate::results::{SqlServerColKind, SqlServerQueryResult, tiberius_to_data_type};
use chrono::Datelike;
use file_type::FileType;
use futures_util::TryStreamExt;
use rsql_driver::{
    BoxFuture, ColumnInfo, DataType, DynConnectionRef, DynTransaction, Error, Metadata, Result,
    ResultSchema, Statement, StatementCache, Transaction, TypedConnection, TypedDriver,
    TypedTransaction, ValueRef, convert_to_at_placeholders, may_invalidate_schema, percent_decode,
    redact_url, temporal, validate_savepoint_name,
};
use sqlparser::dialect::{Dialect, MsSqlDialect};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tiberius::{AuthMethod, Client, Config, EncryptionLevel, Query, QueryItem};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use url::Url;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "sqlserver"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        let password = parsed_url
            .password()
            .map(|pw| percent_decode(pw).into_owned());
        Box::pin(Connection::new(url, password)).await
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

pub struct Connection {
    url: String,
    client: Option<Client<Compat<TcpStream>>>,
    statement_cache: StatementCache<String, Arc<ResultSchema>>,
    dirty: bool,
    needs_cancel: Arc<AtomicBool>,
    poisoned: Arc<AtomicBool>,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .field("dirty", &self.dirty)
            .finish_non_exhaustive()
    }
}

/// Driver-native SQL Server transaction using T-SQL `BEGIN TRANSACTION` / `COMMIT TRANSACTION` /
/// `ROLLBACK TRANSACTION` / `SAVE TRANSACTION`.
///
/// Dropping a [`SqlServerTransaction`] without calling [`commit`](TypedTransaction::commit) or
/// [`rollback`](TypedTransaction::rollback) marks the parent [`Connection`] dirty so
/// [`TypedConnection::reset`] (and [`PooledConnection`](rsql_driver::PooledConnection)) rolls back
/// via `IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION` before reuse.
#[derive(Debug)]
pub struct SqlServerTransaction<'c> {
    connection: &'c mut Connection,
    finished: bool,
}

impl Drop for SqlServerTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.connection.dirty = true;
        }
    }
}

impl TypedTransaction for SqlServerTransaction<'_> {
    type QueryResult<'t>
        = SqlServerQueryResult<'t>
    where
        Self: 't;

    async fn execute_refs<'t, 'p>(
        &'t mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        't: 'p,
    {
        self.connection.execute_refs(sql, params).await
    }

    async fn query_refs<'t, 'p>(
        &'t mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'t>>
    where
        't: 'p,
    {
        self.connection.query_refs(sql, params).await
    }

    async fn prepare<'t, 'p>(&'t mut self, sql: &'p str) -> Result<Statement>
    where
        't: 'p,
    {
        self.connection.prepare(sql).await
    }

    async fn execute_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        't: 'p,
    {
        self.connection.execute_prepared_refs(stmt, params).await
    }

    async fn query_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'t>>
    where
        't: 'p,
    {
        self.connection.query_prepared_refs(stmt, params).await
    }

    async fn savepoint<'t, 'p>(&'t mut self, name: &'p str) -> Result<()>
    where
        't: 'p,
    {
        validate_savepoint_name(name)?;
        self.connection
            .exec_simple(&format!("SAVE TRANSACTION {name}"))
            .await
    }

    fn release_savepoint<'t, 'p>(
        &'t mut self,
        name: &'p str,
    ) -> impl Future<Output = Result<()>> + Send
    where
        't: 'p,
    {
        // T-SQL does not have a `RELEASE SAVEPOINT` statement; savepoints are released with the
        // enclosing transaction.
        std::future::ready(validate_savepoint_name(name))
    }

    async fn rollback_to_savepoint<'t, 'p>(&'t mut self, name: &'p str) -> Result<()>
    where
        't: 'p,
    {
        validate_savepoint_name(name)?;
        self.connection.statement_cache.clear();
        self.connection
            .exec_simple(&format!("ROLLBACK TRANSACTION {name}"))
            .await
    }

    async fn commit(mut self) -> Result<()> {
        self.connection.statement_cache.clear();
        self.connection.exec_simple("COMMIT TRANSACTION").await?;
        self.finished = true;
        Ok(())
    }

    async fn rollback(mut self) -> Result<()> {
        self.connection.statement_cache.clear();
        self.connection
            .exec_simple("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")
            .await?;
        self.finished = true;
        Ok(())
    }
}

#[cfg(any(
    feature = "tls-native-tls",
    feature = "tls-rustls-aws-lc-rs",
    feature = "tls-rustls-ring"
))]
fn ensure_rustls_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[cfg(any(
                feature = "tls-rustls-aws-lc-rs",
                all(feature = "tls-native-tls", not(feature = "tls-rustls-ring"))
            ))]
            let provider = rustls::crypto::aws_lc_rs::default_provider();
            #[cfg(all(not(feature = "tls-rustls-aws-lc-rs"), feature = "tls-rustls-ring"))]
            #[expect(
                deprecated,
                reason = "tls-rustls-ring explicitly selects the ring crypto provider"
            )]
            let provider = rustls::crypto::ring::default_provider();
            drop(provider.install_default());
        }
    });
}

impl Connection {
    #[expect(
        clippy::too_many_lines,
        reason = "URL option parsing, TLS configuration, and TDS handshake stay cohesive"
    )]
    pub(crate) async fn new(url: &str, password: Option<String>) -> Result<Self> {
        let parsed_url = Url::parse(url)?;
        let mut params: HashMap<String, String> = parsed_url
            .query_pairs()
            .map(|(key, value)| (key.to_ascii_lowercase(), value.into_owned()))
            .collect();

        let mut host = parsed_url.host_str().unwrap_or("localhost").to_string();
        let mut port = parsed_url.port().unwrap_or(1433);
        let mut database =
            percent_decode(parsed_url.path().trim_start_matches('/')).replace('/', "");
        let mut username = percent_decode(parsed_url.username()).into_owned();
        let mut password = password;

        if let Some(server) = take_first(&mut params, &["server"]) {
            let (server_host, server_port) = parse_server(&server);
            host = server_host;
            if let Some(server_port) = server_port {
                port = server_port;
            }
        }
        if let Some(database_param) = take_first(&mut params, &["database"]) {
            database = database_param;
        }
        if let Some(user_param) = take_first(
            &mut params,
            &["uid", "username", "user", "user id", "user_id"],
        ) {
            username = user_param;
        }
        if let Some(password_param) = take_first(&mut params, &["password", "pwd"]) {
            password = Some(password_param);
        }

        let integrated_security =
            take_first(&mut params, &["integratedsecurity", "integrated_security"])
                .map(|value| parse_bool(&value, "IntegratedSecurity"))
                .transpose()?
                .unwrap_or(false);
        let trust_server_certificate = take_first(
            &mut params,
            &["trustservercertificate", "trust_server_certificate"],
        )
        .map(|value| parse_bool(&value, "TrustServerCertificate"))
        .transpose()?
        .unwrap_or(false);
        let trust_server_certificate_ca = take_first(
            &mut params,
            &["trustservercertificateca", "trust_server_certificate_ca"],
        );
        let encrypt = take_first(&mut params, &["encrypt"]);
        let legacy_encryption = take_first(&mut params, &["encryption"]);
        let application_name = take_first(
            &mut params,
            &["application name", "applicationname", "application_name"],
        );
        let command_timeout = take_first(&mut params, &["command_timeout", "commandtimeout"])
            .map(|value| parse_command_timeout(&value))
            .transpose()?;

        if let Some(unknown) = params.keys().next() {
            return Err(Error::invalid_url(format!(
                "unsupported SQL Server URL option: '{unknown}'"
            )));
        }

        if trust_server_certificate && trust_server_certificate_ca.is_some() {
            return Err(Error::invalid_url(
                "TrustServerCertificate and TrustServerCertificateCA are mutually exclusive",
            ));
        }

        let host = host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();

        let mut config = Config::new();
        config.host(&host);
        config.port(port);

        if !database.is_empty() {
            config.database(database);
        }

        if integrated_security {
            #[cfg(windows)]
            {
                config.authentication(AuthMethod::Integrated);
            }
            #[cfg(not(windows))]
            {
                return Err(Error::invalid_url(
                    "IntegratedSecurity is only supported on Windows builds",
                ));
            }
        } else if !username.is_empty() {
            config.authentication(AuthMethod::sql_server(
                &username,
                password.as_deref().unwrap_or(""),
            ));
        }

        let encryption_level = if let Some(value) = encrypt {
            parse_encrypt(&value)?
        } else if let Some(value) = legacy_encryption {
            parse_legacy_encryption(&value)?
        } else {
            EncryptionLevel::Required
        };

        #[cfg(not(any(
            feature = "tls-native-tls",
            feature = "tls-rustls-aws-lc-rs",
            feature = "tls-rustls-ring"
        )))]
        {
            if encryption_level != EncryptionLevel::NotSupported
                || trust_server_certificate_ca.is_some()
            {
                return Err(Error::connection(
                    "TLS encryption is required for this SQL Server connection, but rsql_driver_sqlserver was built without TLS support; enable a tls-* feature or set encrypt=DANGER_PLAINTEXT (or encryption=not_supported)",
                ));
            }
            let _ = trust_server_certificate;
        }

        #[cfg(any(
            feature = "tls-native-tls",
            feature = "tls-rustls-aws-lc-rs",
            feature = "tls-rustls-ring"
        ))]
        {
            if trust_server_certificate {
                config.trust_cert();
            } else if let Some(ca_path) = trust_server_certificate_ca {
                config.trust_cert_ca(ca_path);
            }
        }

        config.encryption(encryption_level);

        if let Some(name) = application_name {
            config.application_name(name);
        }
        if let Some(timeout) = command_timeout {
            config.command_timeout(timeout);
        }

        let tcp = TcpStream::connect((host.as_str(), port))
            .await
            .map_err(Error::connection_from)?;
        tcp.set_nodelay(true).map_err(Error::connection_from)?;

        #[cfg(any(
            feature = "tls-native-tls",
            feature = "tls-rustls-aws-lc-rs",
            feature = "tls-rustls-ring"
        ))]
        ensure_rustls_crypto_provider();

        let client = Box::pin(Client::connect(config, tcp.compat_write()))
            .await
            .map_err(|error| map_tiberius_error(&error))?;
        let connection = Self {
            url: url.to_string(),
            client: Some(client),
            statement_cache: StatementCache::default(),
            dirty: false,
            needs_cancel: Arc::new(AtomicBool::new(false)),
            poisoned: Arc::new(AtomicBool::new(false)),
        };

        Ok(connection)
    }

    async fn flush_pending_cancel(&mut self) -> Result<()> {
        if self.needs_cancel.swap(false, Ordering::AcqRel)
            && let Some(client) = self.client.as_mut()
            && let Err(error) = client.cancel_query().await
        {
            if is_connection_poisoning_error(&error) {
                self.dirty = true;
                self.poisoned.store(true, Ordering::Release);
            }
            return Err(map_tiberius_error(&error));
        }
        Ok(())
    }

    fn client_mut(&mut self) -> Result<&mut Client<Compat<TcpStream>>> {
        self.client
            .as_mut()
            .ok_or_else(|| Error::connection("SQL Server connection is closed"))
    }

    async fn exec_simple(&mut self, sql: &str) -> Result<()> {
        self.flush_pending_cancel().await?;
        let poisoned = Arc::clone(&self.poisoned);
        let client = self.client_mut()?;
        let mut stream = client.simple_query(sql).await.map_err(|error| {
            if is_connection_poisoning_error(&error) {
                poisoned.store(true, Ordering::Release);
            }
            map_tiberius_error(&error)
        })?;
        while stream
            .try_next()
            .await
            .map_err(|error| {
                if is_connection_poisoning_error(&error) {
                    poisoned.store(true, Ordering::Release);
                }
                map_tiberius_error(&error)
            })?
            .is_some()
        {}
        Ok(())
    }

    /// Starts a zero-boxing driver-native [`SqlServerTransaction`] (`BEGIN TRANSACTION`).
    ///
    /// # Errors
    /// Returns an error if executing `BEGIN TRANSACTION` fails.
    pub async fn begin_transaction(&mut self) -> Result<SqlServerTransaction<'_>> {
        self.exec_simple("BEGIN TRANSACTION").await?;
        Ok(SqlServerTransaction {
            connection: self,
            finished: false,
        })
    }

    async fn execute_sql_with_params<'p>(
        &mut self,
        raw_sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64> {
        self.flush_pending_cancel().await?;
        let (effective_sql, non_null_indices) = prepare_tsql_for_params(raw_sql, params)?;
        if may_invalidate_schema(effective_sql.as_ref()) {
            self.statement_cache.clear();
        }
        let mut query = Query::new(effective_sql);
        bind_selected_params(&mut query, params, non_null_indices.as_deref())?;
        let poisoned = Arc::clone(&self.poisoned);
        let client = self.client_mut()?;
        let result = query.execute(client).await.map_err(|error| {
            if is_connection_poisoning_error(&error) {
                poisoned.store(true, Ordering::Release);
            }
            map_tiberius_error(&error)
        })?;
        Ok(result.total())
    }

    async fn query_sql_with_params<'c, 'p>(
        &'c mut self,
        raw_sql: &'p str,
        cache_key_sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<SqlServerQueryResult<'c>> {
        self.flush_pending_cancel().await?;
        let (effective_sql, non_null_indices) = prepare_tsql_for_params(raw_sql, params)?;
        let invalidates = may_invalidate_schema(effective_sql.as_ref());
        if invalidates {
            self.statement_cache.clear();
        }
        let mut query = Query::new(effective_sql);
        bind_selected_params(&mut query, params, non_null_indices.as_deref())?;
        let needs_cancel = Arc::clone(&self.needs_cancel);
        let poisoned = Arc::clone(&self.poisoned);
        let client = self
            .client
            .as_mut()
            .ok_or_else(|| Error::connection("SQL Server connection is closed"))?;
        let cache = &mut self.statement_cache;
        let mut query_stream = query.query(client).await.map_err(|error| {
            if is_connection_poisoning_error(&error) {
                poisoned.store(true, Ordering::Release);
            }
            map_tiberius_error(&error)
        })?;

        let (schema, col_kinds) = match query_stream.columns().await.map_err(|error| {
            if is_connection_poisoning_error(&error) {
                poisoned.store(true, Ordering::Release);
            }
            map_tiberius_error(&error)
        })? {
            Some(columns) => {
                let mut col_infos = Vec::with_capacity(columns.len());
                let mut kinds = Vec::with_capacity(columns.len());
                for col in columns {
                    let col_type = col.column_type();
                    col_infos.push(ColumnInfo::with_type(
                        col.name(),
                        tiberius_to_data_type(col_type),
                        format!("{col_type:?}"),
                        None,
                    ));
                    kinds.push(SqlServerColKind::from_column_type(col_type));
                }
                let schema = ResultSchema::new(col_infos);
                let kinds: Arc<[SqlServerColKind]> = Arc::from(kinds);
                if !invalidates && !schema.is_empty() {
                    cache.insert(cache_key_sql.to_string(), Arc::clone(&schema));
                }
                (schema, kinds)
            }
            None => (ResultSchema::empty(), Arc::from([])),
        };

        Ok(SqlServerQueryResult::new(
            schema,
            col_kinds,
            query_stream,
            needs_cancel,
            poisoned,
        ))
    }

    async fn infer_param_declarations(
        &mut self,
        at_sql: &str,
        param_indices: &[usize],
    ) -> Result<String> {
        let poisoned = Arc::clone(&self.poisoned);
        let client = self.client_mut()?;
        let mut query = Query::new("EXEC sp_describe_undeclared_parameters @tsql = @P1");
        query.bind(at_sql);
        let mut inferred: HashMap<String, String> = HashMap::new();
        match query.query(client).await {
            Ok(mut stream) => loop {
                match stream.try_next().await {
                    Ok(Some(QueryItem::Row(row))) => {
                        if let Some(name) = row.try_get::<&str, _>("name").ok().flatten()
                            && let Some(sql_type) = row
                                .try_get::<&str, _>("suggested_system_type_name")
                                .ok()
                                .flatten()
                        {
                            inferred.insert(name.to_ascii_uppercase(), sql_type.to_string());
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(error) if is_non_describable_param_error(&error) => break,
                    Err(error) => {
                        if is_connection_poisoning_error(&error) {
                            poisoned.store(true, Ordering::Release);
                        }
                        return Err(map_tiberius_error(&error));
                    }
                }
            },
            Err(error) if is_non_describable_param_error(&error) => {}
            Err(error) => {
                if is_connection_poisoning_error(&error) {
                    poisoned.store(true, Ordering::Release);
                }
                return Err(map_tiberius_error(&error));
            }
        }
        Ok(build_params_decl(param_indices, &inferred))
    }

    async fn describe_first_result_set(&mut self, at_sql: &str) -> Result<Arc<ResultSchema>> {
        self.flush_pending_cancel().await?;
        let param_indices = extract_at_params(at_sql);
        let params_decl = if param_indices.is_empty() {
            None
        } else {
            Some(
                self.infer_param_declarations(at_sql, &param_indices)
                    .await?,
            )
        };

        let poisoned = Arc::clone(&self.poisoned);
        let client = self.client_mut()?;
        let mut query = if params_decl.is_some() {
            Query::new("EXEC sp_describe_first_result_set @tsql = @P1, @params = @P2")
        } else {
            Query::new("EXEC sp_describe_first_result_set @tsql = @P1")
        };
        query.bind(at_sql);
        if let Some(decl) = &params_decl {
            query.bind(decl.as_str());
        }
        match query.query(client).await {
            Ok(stream) => Self::read_description(stream, &poisoned).await,
            Err(error) => describe_error(&error, &poisoned),
        }
    }

    async fn read_description(
        mut stream: impl futures_util::TryStream<Ok = QueryItem, Error = tiberius::error::Error> + Unpin,
        poisoned: &AtomicBool,
    ) -> Result<Arc<ResultSchema>> {
        let mut cols = Vec::new();
        while let Some(item) = match stream.try_next().await {
            Ok(item) => item,
            Err(error) => return describe_error(&error, poisoned),
        } {
            if let QueryItem::Row(row) = item {
                let is_hidden: bool = row.try_get("is_hidden").ok().flatten().unwrap_or(false);
                if is_hidden {
                    continue;
                }
                let name: &str = row.try_get("name").ok().flatten().unwrap_or("");
                let nullable: Option<bool> = row.try_get("is_nullable").ok().flatten();
                let type_name: &str = row.try_get("system_type_name").ok().flatten().unwrap_or("");
                let data_type = sqlserver_type_name_to_data_type(type_name);
                cols.push(ColumnInfo::with_type(name, data_type, type_name, nullable));
            }
        }
        Ok(ResultSchema::new(cols))
    }
}

// The server can reject metadata discovery for a valid statement with a metadata limitation
// code (`11501..=11528 | 11535..=11555`). Real SQL errors, syntax errors, and transport/protocol
// errors must still propagate to the caller (and poison the connection when appropriate).
fn describe_error(
    error: &tiberius::error::Error,
    poisoned: &AtomicBool,
) -> Result<Arc<ResultSchema>> {
    if is_non_describable_result_error(error) {
        return Ok(ResultSchema::empty());
    }
    if is_connection_poisoning_error(error) {
        poisoned.store(true, Ordering::Release);
    }
    Err(map_tiberius_error(error))
}

const fn is_non_describable_metadata_code(code: u32) -> bool {
    matches!(code, 11_501..=11_528 | 11_535..=11_555)
}

fn is_non_describable_result_error(error: &tiberius::error::Error) -> bool {
    error.code().is_some_and(is_non_describable_metadata_code)
}

fn is_non_describable_param_error(error: &tiberius::error::Error) -> bool {
    error
        .code()
        .is_some_and(|code| matches!(code, 11_501..=11_555))
}

fn build_params_decl(param_indices: &[usize], inferred: &HashMap<String, String>) -> String {
    param_indices
        .iter()
        .map(|idx| {
            let key = format!("@P{idx}");
            let sql_type = inferred.get(&key).map_or("sql_variant", String::as_str);
            format!("{key} {sql_type}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn push_padded_tsql_token(
    out: &mut String,
    token: &str,
    prev_byte: Option<u8>,
    next_byte: Option<u8>,
) {
    if prev_byte.is_some_and(|b| is_tsql_ident_char(char::from(b))) {
        out.push(' ');
    }
    out.push_str(token);
    if next_byte.is_some_and(|b| is_tsql_ident_char(char::from(b))) {
        out.push(' ');
    }
}

fn is_tsql_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '@' | '#' | '$')
}

fn scan_tsql_skip(bytes: &[u8], i: usize) -> Option<usize> {
    match bytes.get(i)? {
        b'\'' => {
            let mut j = i + 1;
            while let Some(&b) = bytes.get(j) {
                j += 1;
                if b == b'\'' {
                    if bytes.get(j) == Some(&b'\'') {
                        j += 1;
                    } else {
                        break;
                    }
                }
            }
            Some(j)
        }
        b'"' => {
            let mut j = i + 1;
            while let Some(&b) = bytes.get(j) {
                j += 1;
                if b == b'"' {
                    if bytes.get(j) == Some(&b'"') {
                        j += 1;
                    } else {
                        break;
                    }
                }
            }
            Some(j)
        }
        b'[' => {
            let mut j = i + 1;
            while let Some(&b) = bytes.get(j) {
                j += 1;
                if b == b']' {
                    if bytes.get(j) == Some(&b']') {
                        j += 1;
                    } else {
                        break;
                    }
                }
            }
            Some(j)
        }
        b'-' if bytes.get(i + 1) == Some(&b'-') => {
            let mut j = i + 2;
            while let Some(&b) = bytes.get(j) {
                j += 1;
                if b == b'\n' {
                    break;
                }
            }
            Some(j)
        }
        b'/' if bytes.get(i + 1) == Some(&b'*') => {
            let mut j = i + 2;
            let mut depth = 1usize;
            while j < bytes.len() && depth > 0 {
                if bytes.get(j) == Some(&b'/') && bytes.get(j + 1) == Some(&b'*') {
                    depth += 1;
                    j += 2;
                } else if bytes.get(j) == Some(&b'*') && bytes.get(j + 1) == Some(&b'/') {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            Some(j)
        }
        _ => None,
    }
}

fn match_at_param(sql: &str, i: usize) -> Option<(usize, usize)> {
    let bytes = sql.as_bytes();
    if bytes.get(i) != Some(&b'@') {
        return None;
    }
    if i > 0
        && sql
            .get(..i)
            .and_then(|prefix| prefix.chars().next_back())
            .is_some_and(is_tsql_ident_char)
    {
        return None;
    }
    if !matches!(bytes.get(i + 1), Some(b'P' | b'p')) {
        return None;
    }
    let mut j = i + 2;
    let digit_start = j;
    while bytes.get(j).is_some_and(u8::is_ascii_digit) {
        j += 1;
    }
    if j == digit_start {
        return None;
    }
    if sql
        .get(j..)
        .and_then(|suffix| suffix.chars().next())
        .is_some_and(is_tsql_ident_char)
    {
        return None;
    }
    let num_str = sql.get(digit_start..j)?;
    let index = num_str.parse::<usize>().ok()?;
    if index == 0 {
        return None;
    }
    Some((index, j))
}

fn extract_at_params(at_sql: &str) -> Vec<usize> {
    let (declared_vars, named_arg_offsets) = collect_non_param_at_positions(at_sql);
    let bytes = at_sql.as_bytes();
    let mut found = BTreeSet::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(next_i) = scan_tsql_skip(bytes, i) {
            i = next_i;
            continue;
        }
        if let Some((idx, next_i)) = match_at_param(at_sql, i) {
            if !declared_vars.contains(&idx) && !named_arg_offsets.contains(&i) {
                found.insert(idx);
            }
            i = next_i;
            continue;
        }
        i += 1;
    }
    found.into_iter().collect()
}

fn check_declared_var_conflict(
    declared_vars: &std::collections::HashSet<usize>,
    bound_count: usize,
) -> Result<()> {
    for idx in 1..=bound_count {
        if declared_vars.contains(&idx) {
            return Err(Error::query(format!(
                "SQL Server T-SQL local variable '@p{idx}' conflicts with bound parameter '@P{idx}'; rename the local variable"
            )));
        }
    }
    Ok(())
}

fn count_question_placeholders(sql: &str) -> usize {
    let bytes = sql.as_bytes();
    let mut count = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(next_i) = scan_tsql_skip(bytes, i) {
            i = next_i;
            continue;
        }
        if bytes.get(i) == Some(&b'?') {
            count += 1;
        }
        i += 1;
    }
    count
}

fn sql_has_question_placeholders(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(next_i) = scan_tsql_skip(bytes, i) {
            i = next_i;
            continue;
        }
        if bytes.get(i) == Some(&b'?') {
            return true;
        }
        i += 1;
    }
    false
}

fn skip_tsql_ws_and_comments(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() {
        if bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
            continue;
        }
        if (bytes.get(i..i + 2) == Some(b"--") || bytes.get(i..i + 2) == Some(b"/*"))
            && let Some(next_i) = scan_tsql_skip(bytes, i)
        {
            i = next_i;
            continue;
        }
        break;
    }
    i
}

fn read_tsql_keyword(sql: &str, i: usize) -> Option<(&str, usize)> {
    let bytes = sql.as_bytes();
    let first = *bytes.get(i)?;
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return None;
    }
    let mut j = i + 1;
    while bytes
        .get(j)
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        j += 1;
    }
    Some((sql.get(i..j)?, j))
}

const fn is_tsql_statement_boundary_keyword(kw: &str) -> bool {
    kw.eq_ignore_ascii_case("SELECT")
        || kw.eq_ignore_ascii_case("INSERT")
        || kw.eq_ignore_ascii_case("UPDATE")
        || kw.eq_ignore_ascii_case("DELETE")
        || kw.eq_ignore_ascii_case("MERGE")
        || kw.eq_ignore_ascii_case("DECLARE")
        || kw.eq_ignore_ascii_case("SET")
        || kw.eq_ignore_ascii_case("BEGIN")
        || kw.eq_ignore_ascii_case("END")
        || kw.eq_ignore_ascii_case("IF")
        || kw.eq_ignore_ascii_case("ELSE")
        || kw.eq_ignore_ascii_case("WHILE")
        || kw.eq_ignore_ascii_case("RETURN")
        || kw.eq_ignore_ascii_case("CREATE")
        || kw.eq_ignore_ascii_case("ALTER")
        || kw.eq_ignore_ascii_case("DROP")
        || kw.eq_ignore_ascii_case("WITH")
        || kw.eq_ignore_ascii_case("EXEC")
        || kw.eq_ignore_ascii_case("EXECUTE")
}

fn is_tsql_followed_by_single_eq(bytes: &[u8], pos: usize) -> bool {
    let after = skip_tsql_ws_and_comments(bytes, pos);
    bytes.get(after) == Some(&b'=') && bytes.get(after + 1) != Some(&b'=')
}

#[derive(Clone, Copy)]
enum TsqlScanMode {
    None,
    Declare { expect_var: bool },
    Exec { seen_proc: bool },
}

fn scan_tsql_at_token(
    sql: &str,
    i: usize,
    paren_depth: usize,
    mode: &mut TsqlScanMode,
    declared_vars: &mut std::collections::HashSet<usize>,
    named_arg_offsets: &mut std::collections::HashSet<usize>,
) -> usize {
    let bytes = sql.as_bytes();
    if let Some((idx, next_i)) = match_at_param(sql, i) {
        if paren_depth == 0 {
            match mode {
                TsqlScanMode::Declare { expect_var } if *expect_var => {
                    declared_vars.insert(idx);
                    *expect_var = false;
                }
                TsqlScanMode::Exec { seen_proc } => {
                    let followed_by_eq = is_tsql_followed_by_single_eq(bytes, next_i);
                    if *seen_proc {
                        if followed_by_eq {
                            named_arg_offsets.insert(i);
                        }
                    } else if !followed_by_eq {
                        *seen_proc = true;
                    }
                }
                _ => {}
            }
        }
        return next_i;
    }
    let mut end = i + 1;
    while bytes
        .get(end)
        .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(*c, b'_' | b'$' | b'#'))
    {
        end += 1;
    }
    if paren_depth == 0 {
        match mode {
            TsqlScanMode::Declare { expect_var } => *expect_var = false,
            TsqlScanMode::Exec { seen_proc }
                if !*seen_proc && !is_tsql_followed_by_single_eq(bytes, end) =>
            {
                *seen_proc = true;
            }
            _ => {}
        }
    }
    end
}

/// Collects `@P<n>` indices declared as T-SQL local variables (`DECLARE @p1 ...`) and byte
/// offsets of named stored-procedure arguments (`EXEC proc @p1 = ...`) so parameter rewriting
/// never corrupts user-defined T-SQL identifiers.
fn collect_non_param_at_positions(
    sql: &str,
) -> (
    std::collections::HashSet<usize>,
    std::collections::HashSet<usize>,
) {
    let bytes = sql.as_bytes();
    let mut declared_vars = std::collections::HashSet::new();
    let mut named_arg_offsets = std::collections::HashSet::new();
    let mut mode = TsqlScanMode::None;
    let mut paren_depth = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if let Some(next_i) = scan_tsql_skip(bytes, i) {
            if paren_depth == 0
                && matches!(mode, TsqlScanMode::Exec { seen_proc: false })
                && matches!(bytes.get(i), Some(b'[' | b'"'))
            {
                mode = TsqlScanMode::Exec { seen_proc: true };
            }
            i = next_i;
            continue;
        }
        let Some(&b) = bytes.get(i) else {
            break;
        };
        match b {
            b'(' => {
                paren_depth += 1;
                i += 1;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                i += 1;
            }
            b';' => {
                mode = TsqlScanMode::None;
                i += 1;
            }
            b',' if paren_depth == 0 => {
                if let TsqlScanMode::Declare { expect_var } = &mut mode {
                    *expect_var = true;
                }
                i += 1;
            }
            b'@' => {
                i = scan_tsql_at_token(
                    sql,
                    i,
                    paren_depth,
                    &mut mode,
                    &mut declared_vars,
                    &mut named_arg_offsets,
                );
            }
            _ => {
                if let Some((kw, next_i)) = read_tsql_keyword(sql, i) {
                    if paren_depth == 0 {
                        if kw.eq_ignore_ascii_case("DECLARE") {
                            mode = TsqlScanMode::Declare { expect_var: true };
                        } else if kw.eq_ignore_ascii_case("EXEC")
                            || kw.eq_ignore_ascii_case("EXECUTE")
                        {
                            mode = TsqlScanMode::Exec { seen_proc: false };
                        } else if is_tsql_statement_boundary_keyword(kw) {
                            mode = TsqlScanMode::None;
                        } else if let TsqlScanMode::Exec { seen_proc } = &mut mode {
                            *seen_proc = true;
                        }
                    }
                    i = next_i;
                } else {
                    i += 1;
                }
            }
        }
    }

    (declared_vars, named_arg_offsets)
}

/// Converts `?` placeholders directly to `NULL` / sequential `@P1..@Pm` (never touching existing
/// T-SQL `@P<n>` local variables or named stored-procedure arguments), or rewrites explicit
/// `@P<n>` placeholders when no `?` placeholders are present.
fn prepare_tsql_for_params<'a>(
    raw_sql: &'a str,
    params: &[ValueRef<'_>],
) -> Result<(Cow<'a, str>, Option<Vec<usize>>)> {
    if !sql_has_question_placeholders(raw_sql) {
        return rewrite_null_params(raw_sql, params);
    }

    let bytes = raw_sql.as_bytes();
    let mut out = String::with_capacity(raw_sql.len() + params.len() * 3);
    let mut non_null_indices = Vec::with_capacity(params.len());
    let mut has_null = false;
    let mut param_idx = 0usize;
    let mut next_at_idx = 0usize;
    let mut i = 0usize;
    let mut last_copied = 0usize;

    while i < bytes.len() {
        if let Some(next_i) = scan_tsql_skip(bytes, i) {
            i = next_i;
            continue;
        }
        if bytes.get(i) == Some(&b'?') {
            if let Some(prefix) = raw_sql.get(last_copied..i) {
                out.push_str(prefix);
            }
            let prev_byte = i.checked_sub(1).and_then(|idx| bytes.get(idx).copied());
            let next_byte = bytes.get(i + 1).copied();
            if matches!(params.get(param_idx), Some(ValueRef::Null)) {
                has_null = true;
                push_padded_tsql_token(&mut out, "NULL", prev_byte, next_byte);
            } else {
                next_at_idx += 1;
                if param_idx < params.len() {
                    non_null_indices.push(param_idx);
                }
                let token = format!("@P{next_at_idx}");
                push_padded_tsql_token(&mut out, &token, prev_byte, next_byte);
            }
            param_idx += 1;
            i += 1;
            last_copied = i;
            continue;
        }
        i += 1;
    }

    if param_idx != params.len() {
        return Err(Error::query(format!(
            "SQL Server parameter count mismatch: query has {param_idx} '?' placeholder(s), but {} parameter(s) were provided",
            params.len()
        )));
    }

    let (declared_vars, _) = collect_non_param_at_positions(raw_sql);
    check_declared_var_conflict(&declared_vars, next_at_idx)?;

    if let Some(tail) = raw_sql.get(last_copied..) {
        out.push_str(tail);
    }

    let selected = has_null.then_some(non_null_indices);
    Ok((Cow::Owned(out), selected))
}

/// Rewrites any `@Pk` placeholder whose bound parameter is `ValueRef::Null` into a SQL `NULL`
/// literal and renumbers remaining non-null `@P1..@Pm` parameters.
///
/// Preserves T-SQL local variables declared via `DECLARE @p<n>` and named stored-procedure
/// arguments (`EXEC proc @p<n> = ...`), and rejects excess bound parameters so extra `Null`
/// values are never silently dropped.
fn rewrite_null_params<'a>(
    at_sql: &'a str,
    params: &[ValueRef<'_>],
) -> Result<(Cow<'a, str>, Option<Vec<usize>>)> {
    if params.is_empty() {
        return Ok((Cow::Borrowed(at_sql), None));
    }

    let (declared_vars, named_arg_offsets) = collect_non_param_at_positions(at_sql);
    let mut referenced = BTreeSet::new();
    let bytes = at_sql.as_bytes();
    let mut scan_i = 0usize;
    while scan_i < bytes.len() {
        if let Some(next_i) = scan_tsql_skip(bytes, scan_i) {
            scan_i = next_i;
            continue;
        }
        if let Some((idx, next_i)) = match_at_param(at_sql, scan_i) {
            if !declared_vars.contains(&idx) && !named_arg_offsets.contains(&scan_i) {
                referenced.insert(idx);
            }
            scan_i = next_i;
            continue;
        }
        scan_i += 1;
    }

    let max_referenced = referenced.iter().next_back().copied().unwrap_or(0);
    if params.len() > max_referenced {
        return Err(Error::query(format!(
            "SQL Server parameter count mismatch: query references up to @P{max_referenced}, but {} parameter(s) were provided",
            params.len()
        )));
    }

    if !params.iter().any(|p| matches!(p, ValueRef::Null)) {
        check_declared_var_conflict(&declared_vars, params.len())?;
        return Ok((Cow::Borrowed(at_sql), None));
    }

    let mut renumber = Vec::with_capacity(params.len());
    let mut non_null_indices = Vec::with_capacity(params.len());
    let mut next_param = 0usize;
    for (i, param) in params.iter().enumerate() {
        if matches!(param, ValueRef::Null) {
            renumber.push(None);
        } else {
            next_param += 1;
            renumber.push(Some(next_param));
            non_null_indices.push(i);
        }
    }
    check_declared_var_conflict(&declared_vars, next_param)?;

    let mut out = String::with_capacity(at_sql.len());
    let mut i = 0usize;
    let mut last_copied = 0usize;
    while i < bytes.len() {
        if let Some(next_i) = scan_tsql_skip(bytes, i) {
            i = next_i;
            continue;
        }
        if let Some((idx, next_i)) = match_at_param(at_sql, i)
            && !declared_vars.contains(&idx)
            && !named_arg_offsets.contains(&i)
            && let Some(mapping) = renumber.get(idx - 1)
        {
            if let Some(prefix) = at_sql.get(last_copied..i) {
                out.push_str(prefix);
            }
            let prev_byte = i.checked_sub(1).and_then(|idx| bytes.get(idx).copied());
            let next_byte = bytes.get(next_i).copied();
            match mapping {
                None => push_padded_tsql_token(&mut out, "NULL", prev_byte, next_byte),
                Some(new_idx) => {
                    let token = format!("@P{new_idx}");
                    push_padded_tsql_token(&mut out, &token, prev_byte, next_byte);
                }
            }
            i = next_i;
            last_copied = next_i;
            continue;
        }
        i += 1;
    }
    if let Some(tail) = at_sql.get(last_copied..) {
        out.push_str(tail);
    }
    Ok((Cow::Owned(out), Some(non_null_indices)))
}

fn bind_selected_params<'p>(
    query: &mut Query<'p>,
    params: &'p [ValueRef<'p>],
    non_null_indices: Option<&[usize]>,
) -> Result<()> {
    match non_null_indices {
        Some(indices) => {
            for &idx in indices {
                if let Some(value) = params.get(idx) {
                    bind_tiberius_value(query, value)?;
                }
            }
        }
        None => {
            for value in params {
                bind_tiberius_value(query, value)?;
            }
        }
    }
    Ok(())
}

fn take_first(params: &mut HashMap<String, String>, keys: &[&str]) -> Option<String> {
    let mut found = None;
    for key in keys {
        if let Some(value) = params.remove(*key)
            && found.is_none()
        {
            found = Some(value);
        }
    }
    found
}

fn parse_bool(value: &str, name: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "yes" => Ok(true),
        "false" | "no" => Ok(false),
        other => Err(Error::invalid_url(format!(
            "invalid value '{other}' for {name}; expected true, false, yes, or no"
        ))),
    }
}

fn parse_encrypt(value: &str) -> Result<EncryptionLevel> {
    if value.eq_ignore_ascii_case("DANGER_PLAINTEXT") {
        return Ok(EncryptionLevel::NotSupported);
    }
    Ok(if parse_bool(value, "encrypt")? {
        EncryptionLevel::Required
    } else {
        EncryptionLevel::Off
    })
}

fn parse_legacy_encryption(value: &str) -> Result<EncryptionLevel> {
    match value.to_ascii_lowercase().as_str() {
        "off" => Ok(EncryptionLevel::Off),
        "on" => Ok(EncryptionLevel::On),
        "not_supported" => Ok(EncryptionLevel::NotSupported),
        "required" => Ok(EncryptionLevel::Required),
        other => Err(Error::invalid_url(format!(
            "invalid value '{other}' for encryption; expected off, on, not_supported, or required"
        ))),
    }
}

fn parse_command_timeout(value: &str) -> Result<Option<Duration>> {
    let trimmed = value.trim();
    if trimmed == "0" || trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("off")
    {
        return Ok(None);
    }
    let duration = if let Some(ms) = trimmed.strip_suffix("ms") {
        let parsed: u64 = ms.trim().parse().map_err(|error| {
            Error::invalid_url(format!("invalid command_timeout '{value}': {error}"))
        })?;
        Duration::from_millis(parsed)
    } else if let Some(secs) = trimmed.strip_suffix('s') {
        let parsed: u64 = secs.trim().parse().map_err(|error| {
            Error::invalid_url(format!("invalid command_timeout '{value}': {error}"))
        })?;
        Duration::from_secs(parsed)
    } else {
        let parsed: u64 = trimmed.parse().map_err(|error| {
            Error::invalid_url(format!("invalid command_timeout '{value}': {error}"))
        })?;
        Duration::from_secs(parsed)
    };
    Ok((!duration.is_zero()).then_some(duration))
}

fn parse_server(server: &str) -> (String, Option<u16>) {
    let trimmed = server.strip_prefix("tcp:").unwrap_or(server);
    if let Some((host, port)) = trimmed.rsplit_once(',')
        && let Ok(port) = port.trim().parse::<u16>()
    {
        return (host.trim().to_string(), Some(port));
    }
    (trimmed.to_string(), None)
}

impl TypedConnection for Connection {
    type QueryResult<'c> = SqlServerQueryResult<'c>;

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
        self.execute_sql_with_params(sql, params).await
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let cache_key = convert_to_at_placeholders(sql);
        self.query_sql_with_params(sql, cache_key.as_ref(), params)
            .await
    }

    async fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> Result<Statement>
    where
        'c: 'p,
    {
        let question_count = count_question_placeholders(sql);
        if question_count > 0 {
            let (declared_vars, _) = collect_non_param_at_positions(sql);
            check_declared_var_conflict(&declared_vars, question_count)?;
        }
        let rewritten = convert_to_at_placeholders(sql);
        if let Some(cached) = self.statement_cache.get(rewritten.as_ref()) {
            return Ok(Statement::with_rewritten_sql(
                sql,
                rewritten.as_ref(),
                Arc::clone(cached),
            ));
        }

        let invalidates = may_invalidate_schema(rewritten.as_ref());
        if invalidates {
            self.statement_cache.clear();
        }
        let schema = self.describe_first_result_set(rewritten.as_ref()).await?;
        if !schema.is_empty() && !invalidates {
            self.statement_cache
                .insert(rewritten.as_ref().to_string(), Arc::clone(&schema));
        }
        Ok(Statement::with_rewritten_sql(
            sql,
            rewritten.as_ref(),
            schema,
        ))
    }

    async fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        'c: 'p,
    {
        self.execute_sql_with_params(stmt.sql(), params).await
    }

    async fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        self.query_sql_with_params(stmt.sql(), stmt.effective_sql(), params)
            .await
    }

    async fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> Result<u64>
    where
        'c: 'p,
    {
        self.statement_cache.clear();
        self.exec_simple(sql).await?;
        Ok(0)
    }

    async fn is_healthy(&mut self) -> bool {
        if self.poisoned.load(Ordering::Acquire) || self.client.is_none() {
            return false;
        }
        if self.flush_pending_cancel().await.is_err() {
            return false;
        }
        let poisoned = Arc::clone(&self.poisoned);
        let Some(client) = self.client.as_mut() else {
            return false;
        };
        let Ok(mut stream) = client.simple_query("SELECT 1").await else {
            poisoned.store(true, Ordering::Release);
            return false;
        };
        loop {
            match stream.try_next().await {
                Ok(Some(_)) => {}
                Ok(None) => return true,
                Err(_) => {
                    poisoned.store(true, Ordering::Release);
                    return false;
                }
            }
        }
    }

    async fn close(&mut self) -> Result<()> {
        self.statement_cache.clear();
        if let Some(client) = self.client.take() {
            client
                .close()
                .await
                .map_err(|error| map_tiberius_error(&error))?;
        }
        Ok(())
    }

    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        Box::pin(async move {
            let tx = self.begin_transaction().await?;
            Ok(Box::new(DynTransaction::new(tx)) as Box<dyn Transaction + 'c>)
        })
    }

    fn is_dirty(&self) -> bool {
        self.dirty
            || self.client.is_none()
            || self.poisoned.load(Ordering::Acquire)
            || self.needs_cancel.load(Ordering::Acquire)
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    async fn reset(&mut self) -> Result<()> {
        self.statement_cache.clear();
        if self.poisoned.load(Ordering::Acquire) {
            return Err(Error::connection(
                "SQL Server connection is desynchronized; evicting connection",
            ));
        }
        if self.dirty {
            self.needs_cancel.store(true, Ordering::Release);
        }
        self.flush_pending_cancel().await?;
        self.exec_simple("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")
            .await?;
        self.dirty = false;
        Ok(())
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = metadata::get_metadata(&mut DynConnectionRef(self)).await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(MsSqlDialect {})
    }
}

pub(crate) fn map_sqlserver_error_code(code: u32, message: &str) -> Error {
    // SQL Server deadlock (1205), lock timeout (1222), and Azure SQL transient error codes.
    let retryable = matches!(
        code,
        1205 | 1222 | 10928 | 10929 | 40197 | 40501 | 40613 | 49918 | 49919 | 49920
    );
    Error::query_with_state(message.to_string(), Some(code.to_string()), retryable)
}

pub(crate) const fn is_connection_poisoning_error(error: &tiberius::error::Error) -> bool {
    !matches!(
        error,
        tiberius::error::Error::Server(_) | tiberius::error::Error::Conversion(_)
    )
}

pub(crate) fn map_tiberius_error(error: &tiberius::error::Error) -> Error {
    match error {
        tiberius::error::Error::Server(token) => {
            map_sqlserver_error_code(token.code(), token.message())
        }
        tiberius::error::Error::Conversion(_)
        | tiberius::error::Error::Utf8
        | tiberius::error::Error::Utf16
        | tiberius::error::Error::ParseInt(_)
        | tiberius::error::Error::Encoding(_) => Error::decode(error.to_string()),
        tiberius::error::Error::BulkInput(_) => Error::io(error.to_string()),
        _ => Error::connection(error.to_string()),
    }
}

fn sqlserver_type_name_to_data_type(type_name: &str) -> DataType {
    let base = type_name
        .split('(')
        .next()
        .unwrap_or(type_name)
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "bit" => DataType::Bool,
        "tinyint" => DataType::U8,
        "smallint" => DataType::I16,
        "int" => DataType::I32,
        "bigint" => DataType::I64,
        "real" => DataType::F32,
        "float" | "money" | "smallmoney" => DataType::F64,
        "decimal" | "numeric" => DataType::Decimal,
        "char" | "varchar" | "text" | "nchar" | "nvarchar" | "ntext" | "xml" | "sysname" => {
            DataType::Str
        }
        "binary" | "varbinary" | "image" | "timestamp" | "rowversion" => DataType::Bytes,
        "uniqueidentifier" => DataType::Uuid,
        "date" => DataType::Date,
        "time" => DataType::Time,
        "datetime" | "smalldatetime" | "datetime2" | "datetimeoffset" => DataType::DateTime,
        _ => DataType::Unknown,
    }
}

fn validate_sqlserver_year(year: i32, context: &str) -> Result<()> {
    if !(1..=9999).contains(&year) {
        return Err(Error::conversion(format!(
            "SQL Server {context} year {year} is outside supported range 0001..=9999"
        )));
    }
    Ok(())
}

fn bind_tiberius_value<'p>(query: &mut Query<'p>, value: &'p ValueRef<'p>) -> Result<()> {
    match value {
        ValueRef::Null => query.bind(Option::<&str>::None),
        ValueRef::Bool(v) => query.bind(*v),
        ValueRef::I8(v) => query.bind(i16::from(*v)),
        ValueRef::I16(v) => query.bind(*v),
        ValueRef::I32(v) => query.bind(*v),
        ValueRef::I64(v) => query.bind(*v),
        ValueRef::U8(v) => query.bind(*v),
        ValueRef::U16(v) => query.bind(i32::from(*v)),
        ValueRef::U32(v) => query.bind(i64::from(*v)),
        ValueRef::U64(v) => {
            let signed = i64::try_from(*v).map_err(|error| {
                Error::conversion(format!(
                    "u64 parameter {v} exceeds SQL Server BIGINT range: {error}"
                ))
            })?;
            query.bind(signed);
        }
        ValueRef::F32(v) => query.bind(*v),
        ValueRef::F64(v) => query.bind(*v),
        ValueRef::Str(v) | ValueRef::Json(v) => query.bind(*v),
        ValueRef::Bytes(v) => query.bind(*v),
        ValueRef::Decimal(v) => query.bind(*v),
        ValueRef::Date(v) => {
            validate_sqlserver_year(i32::from(v.year()), "DATE")?;
            query.bind(temporal::date(*v)?);
        }
        ValueRef::Time(v) => query.bind(temporal::time(*v)?),
        ValueRef::DateTime(v) => {
            validate_sqlserver_year(i32::from(v.year()), "DATETIME2")?;
            query.bind(temporal::datetime(*v)?);
        }
        ValueRef::Timestamp(ts) => {
            let utc = temporal::timestamp(*ts)?;
            validate_sqlserver_year(utc.year(), "DATETIMEOFFSET")?;
            query.bind(utc.fixed_offset());
        }
        ValueRef::Uuid(v) => query.bind(*v),
        ValueRef::Array(_) | ValueRef::Map(_) => {
            let json = serde_json::to_string(value).map_err(|error| {
                Error::conversion(format!("failed to serialize parameter as JSON: {error}"))
            })?;
            query.bind(json);
        }
        _ => query.bind(value.to_string()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{Driver as DynDriverTrait, ErrorKind, Value};
    use tokio::net::TcpListener;

    #[cfg(any(
        feature = "tls-native-tls",
        feature = "tls-rustls-aws-lc-rs",
        feature = "tls-rustls-ring"
    ))]
    #[test]
    fn test_ensure_rustls_crypto_provider_installs_default() {
        ensure_rustls_crypto_provider();
        assert!(rustls::crypto::CryptoProvider::get_default().is_some());
    }

    #[test]
    fn test_driver_identifier_and_file_type() {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "sqlserver");
        assert_eq!(DynDriverTrait::identifier(&driver), "sqlserver");
        assert_eq!(format!("{driver:?}"), "Driver");
        let ft = FileType::from_bytes(b"hello world");
        assert!(!TypedDriver::supports_file_type(&driver, ft));
        assert!(!DynDriverTrait::supports_file_type(&driver, ft));
    }

    #[test]
    fn test_take_first() {
        let mut map = HashMap::from([
            ("user".to_string(), "alice".to_string()),
            ("uid".to_string(), "bob".to_string()),
            ("other".to_string(), "keep".to_string()),
        ]);
        assert_eq!(
            take_first(&mut map, &["uid", "user"]),
            Some("bob".to_string())
        );
        assert!(!map.contains_key("uid"));
        assert!(!map.contains_key("user"));
        assert_eq!(map.get("other").map(String::as_str), Some("keep"));
        assert_eq!(take_first(&mut map, &["missing"]), None);
    }

    #[test]
    fn test_parse_bool_and_encrypt() -> Result<()> {
        assert!(parse_bool("true", "flag")?);
        assert!(parse_bool("TRUE", "flag")?);
        assert!(parse_bool("yes", "flag")?);
        assert!(!parse_bool("false", "flag")?);
        assert!(!parse_bool("NO", "flag")?);
        assert!(matches!(
            parse_bool("maybe", "flag").map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));

        assert!(matches!(
            parse_encrypt("DANGER_PLAINTEXT")?,
            EncryptionLevel::NotSupported
        ));
        assert!(matches!(
            parse_encrypt("danger_plaintext")?,
            EncryptionLevel::NotSupported
        ));
        assert!(matches!(parse_encrypt("true")?, EncryptionLevel::Required));
        assert!(matches!(parse_encrypt("false")?, EncryptionLevel::Off));
        assert!(matches!(
            parse_encrypt("bogus").map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        Ok(())
    }

    #[test]
    fn test_parse_legacy_encryption_and_server() -> Result<()> {
        assert!(matches!(
            parse_legacy_encryption("off")?,
            EncryptionLevel::Off
        ));
        assert!(matches!(
            parse_legacy_encryption("ON")?,
            EncryptionLevel::On
        ));
        assert!(matches!(
            parse_legacy_encryption("not_supported")?,
            EncryptionLevel::NotSupported
        ));
        assert!(matches!(
            parse_legacy_encryption("required")?,
            EncryptionLevel::Required
        ));
        assert!(matches!(
            parse_legacy_encryption("bogus").map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));

        assert_eq!(
            parse_server("tcp:db.example.com,1434"),
            ("db.example.com".to_string(), Some(1434))
        );
        assert_eq!(
            parse_server("db.example.com, 1435"),
            ("db.example.com".to_string(), Some(1435))
        );
        assert_eq!(
            parse_server("tcp:db.example.com"),
            ("db.example.com".to_string(), None)
        );
        assert_eq!(
            parse_server("db.example.com,notaport"),
            ("db.example.com,notaport".to_string(), None)
        );
        Ok(())
    }

    #[test]
    fn test_bind_tiberius_value_all_variants() -> Result<()> {
        let bytes = [1u8, 2, 3];
        let array_items = [Value::I32(1), Value::I32(2)];
        let params = [
            ValueRef::Null,
            ValueRef::Bool(true),
            ValueRef::I8(-8),
            ValueRef::I16(-16),
            ValueRef::I32(-32),
            ValueRef::I64(-64),
            ValueRef::I128(-128),
            ValueRef::U8(8),
            ValueRef::U16(16),
            ValueRef::U32(32),
            ValueRef::U64(64),
            ValueRef::U128(128),
            ValueRef::F32(1.5),
            ValueRef::F64(2.5),
            ValueRef::Str("hello"),
            ValueRef::Json(r#"{"k":1}"#),
            ValueRef::Bytes(&bytes),
            ValueRef::Decimal(rust_decimal::Decimal::new(1234, 2)),
            ValueRef::Date(jiff::civil::date(2024, 6, 15)),
            ValueRef::Time(jiff::civil::time(12, 34, 56, 789_000_000)),
            ValueRef::DateTime(jiff::civil::datetime(2024, 6, 15, 12, 34, 56, 789_000_000)),
            ValueRef::Timestamp(jiff::Timestamp::UNIX_EPOCH),
            ValueRef::Timestamp(jiff::Timestamp::constant(0, -1)),
            ValueRef::Uuid(uuid::Uuid::nil()),
            ValueRef::Array(&array_items),
        ];
        let overflow = ValueRef::U64(u64::MAX);
        let mut query = Query::new("SELECT @P1");
        for value in &params {
            bind_tiberius_value(&mut query, value)?;
        }
        assert!(matches!(
            bind_tiberius_value(&mut query, &overflow).map_err(Error::into_kind),
            Err(ErrorKind::ConversionError(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_connection_url_validation() {
        let driver = Driver;
        assert!(matches!(
            TypedDriver::connect(&driver, "not a url")
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            DynDriverTrait::connect(&driver, "not a url")
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new("not a url", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new(
                "sqlserver://localhost?TrustServerCertificate=true&TrustServerCertificateCA=/ca.pem",
                None
            )
            .await
            .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        #[cfg(not(windows))]
        assert!(matches!(
            Connection::new("sqlserver://localhost?IntegratedSecurity=true", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new("sqlserver://localhost?IntegratedSecurity=bad", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new("sqlserver://localhost?TrustServerCertificate=bad", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new("sqlserver://localhost?encrypt=bad", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new("sqlserver://localhost?encryption=bad", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
    }

    #[tokio::test]
    async fn test_connection_handshake_failure() -> Result<()> {
        let driver = Driver;
        // Bind a local TCP listener that immediately drops accepted connections so
        // Connection::new executes config construction, TCP connect, nodelay, and handshake error.
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let accept_task = tokio::spawn(async move {
            for _ in 0..3 {
                let (stream, _) = listener.accept().await.expect("accept test connection");
                drop(stream);
            }
        });

        let url1 = format!(
            "sqlserver://sa:pass@127.0.0.1:{port}/mydb?server=tcp:127.0.0.1,{port}&database=otherdb&uid=sa&pwd=secret&TrustServerCertificate=true&encrypt=DANGER_PLAINTEXT&application%20name=rsql"
        );
        assert!(matches!(
            TypedDriver::connect(&driver, &url1)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::Connection(_))
        ));

        let url2 = format!(
            "sqlserver://127.0.0.1:{port}?server=127.0.0.1&TrustServerCertificateCA=/nonexistent/ca.pem&encryption=off&ApplicationName=rsql2"
        );
        assert!(matches!(
            Connection::new(&url2, None).await.map_err(Error::into_kind),
            Err(ErrorKind::Connection(_))
        ));

        let url3 = format!("sqlserver://127.0.0.1:{port}");
        assert!(matches!(
            Connection::new(&url3, None).await.map_err(Error::into_kind),
            Err(ErrorKind::Connection(_))
        ));

        accept_task.await.expect("handshake listener");
        Ok(())
    }

    #[test]
    fn test_map_tiberius_error_variants() {
        let poisoned = AtomicBool::new(false);
        assert!(
            describe_error(
                &tiberius::error::Error::Protocol("bad tds".into()),
                &poisoned
            )
            .is_err()
        );
        assert!(poisoned.load(Ordering::Acquire));
        for code in [
            1205, 1222, 10928, 10929, 40197, 40501, 40613, 49918, 49919, 49920,
        ] {
            let err = map_sqlserver_error_code(code, "transient");
            assert!(err.is_retryable(), "code {code} should be retryable");
            assert_eq!(err.sqlstate(), Some(code.to_string()).as_deref());
        }
        let non_retryable = map_sqlserver_error_code(2627, "duplicate key");
        assert!(!non_retryable.is_retryable());
        assert_eq!(non_retryable.sqlstate(), Some("2627"));

        assert!(matches!(
            map_tiberius_error(&tiberius::error::Error::Io {
                kind: std::io::ErrorKind::ConnectionReset,
                message: "reset".to_string(),
            })
            .kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_tiberius_error(&tiberius::error::Error::Tls("bad cert".to_string())).kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_tiberius_error(&tiberius::error::Error::Protocol("bad tds".into())).kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_tiberius_error(&tiberius::error::Error::Routing {
                host: "db2".to_string(),
                port: 1433,
            })
            .kind(),
            ErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_tiberius_error(&tiberius::error::Error::Conversion("bad conv".into())).kind(),
            ErrorKind::Decode(_)
        ));
        assert!(matches!(
            map_tiberius_error(&tiberius::error::Error::Utf8).kind(),
            ErrorKind::Decode(_)
        ));
        assert!(matches!(
            map_tiberius_error(&tiberius::error::Error::Utf16).kind(),
            ErrorKind::Decode(_)
        ));
        assert!(matches!(
            map_tiberius_error(&tiberius::error::Error::Encoding("bad enc".into())).kind(),
            ErrorKind::Decode(_)
        ));
        assert!(matches!(
            map_tiberius_error(&tiberius::error::Error::BulkInput("bad bulk".into())).kind(),
            ErrorKind::IoError(_)
        ));
    }

    #[test]
    fn test_sqlserver_type_name_to_data_type() {
        assert_eq!(sqlserver_type_name_to_data_type("bit"), DataType::Bool);
        assert_eq!(sqlserver_type_name_to_data_type("tinyint"), DataType::U8);
        assert_eq!(sqlserver_type_name_to_data_type("smallint"), DataType::I16);
        assert_eq!(sqlserver_type_name_to_data_type("int"), DataType::I32);
        assert_eq!(sqlserver_type_name_to_data_type("bigint"), DataType::I64);
        assert_eq!(sqlserver_type_name_to_data_type("real"), DataType::F32);
        assert_eq!(sqlserver_type_name_to_data_type("float"), DataType::F64);
        assert_eq!(
            sqlserver_type_name_to_data_type("decimal(18,2)"),
            DataType::Decimal
        );
        assert_eq!(
            sqlserver_type_name_to_data_type("nvarchar(100)"),
            DataType::Str
        );
        assert_eq!(
            sqlserver_type_name_to_data_type("varbinary(max)"),
            DataType::Bytes
        );
        assert_eq!(
            sqlserver_type_name_to_data_type("uniqueidentifier"),
            DataType::Uuid
        );
        assert_eq!(sqlserver_type_name_to_data_type("date"), DataType::Date);
        assert_eq!(sqlserver_type_name_to_data_type("time(7)"), DataType::Time);
        assert_eq!(
            sqlserver_type_name_to_data_type("datetimeoffset(7)"),
            DataType::DateTime
        );
        assert_eq!(
            sqlserver_type_name_to_data_type("sql_variant"),
            DataType::Unknown
        );
    }

    #[tokio::test]
    async fn test_closed_connection_and_cached_prepare() -> Result<()> {
        let mut conn = Connection {
            url: "sqlserver://sa:SuperSecret@localhost:1433/db".to_string(),
            client: None,
            statement_cache: StatementCache::default(),
            dirty: false,
            needs_cancel: Arc::new(AtomicBool::new(false)),
            poisoned: Arc::new(AtomicBool::new(false)),
        };
        assert_eq!(conn.url(), "sqlserver://sa:SuperSecret@localhost:1433/db");
        let debug_str = format!("{conn:?}");
        assert!(debug_str.contains("Connection"));
        assert!(!debug_str.contains("SuperSecret"));
        assert!(!conn.is_healthy().await);
        assert!(conn.is_dirty());
        assert!(conn.reset().await.is_err());
        conn.close().await?;
        assert!(conn.is_dirty());

        let tx = SqlServerTransaction {
            connection: &mut conn,
            finished: false,
        };
        assert!(tx.commit().await.is_err());
        assert!(conn.is_dirty());
        conn.dirty = false;
        let tx = SqlServerTransaction {
            connection: &mut conn,
            finished: false,
        };
        assert!(tx.rollback().await.is_err());
        assert!(conn.is_dirty());

        // Cached prepare returns schema without hitting server.
        conn.statement_cache.insert(
            "SELECT id FROM t WHERE id = @P1".to_string(),
            ResultSchema::from_names(["id"]),
        );
        let stmt = conn.prepare("SELECT id FROM t WHERE id = ?").await?;
        assert_eq!(stmt.effective_sql(), "SELECT id FROM t WHERE id = @P1");
        assert_eq!(stmt.schema().len(), 1);

        // The old schema must be evicted even if describing the DDL fails.
        assert!(conn.prepare("CREATE TABLE t (id INT)").await.is_err());
        assert!(conn.statement_cache.is_empty());

        // Uncached prepare and execution on closed connection return Connection error.
        assert!(matches!(
            conn.prepare("SELECT 1").await.map_err(Error::into_kind),
            Err(ErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.execute_refs("INSERT INTO t VALUES (?)", &[ValueRef::I32(1)])
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.query_refs("SELECT 1", &[])
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.execute_prepared_refs(&stmt, &[ValueRef::I32(1)])
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.query_prepared_refs(&stmt, &[ValueRef::I32(1)])
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.execute_batch("SELECT 1")
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::Connection(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn describe_propagates_stream_errors() {
        let stream = futures_util::stream::iter([Err(tiberius::error::Error::Protocol(
            "broken description".into(),
        ))]);
        let poisoned = AtomicBool::new(false);
        let error = Connection::read_description(stream, &poisoned)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("broken description"));
        assert!(poisoned.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn describe_skips_hidden_columns() {
        use tiberius::{ColumnData, ColumnType};
        let hidden = tiberius::Row::builder()
            .column("is_hidden", ColumnType::Bit, ColumnData::Bit(Some(true)))
            .build();
        let stream = futures_util::stream::iter([Ok(QueryItem::Row(hidden))]);
        let poisoned = AtomicBool::new(false);
        assert!(
            Connection::read_description(stream, &poisoned)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(!poisoned.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn test_sqlserver_transaction_failure_and_cancellation_marks_dirty() {
        let mut conn = Connection {
            url: "sqlserver://sa:SuperSecret@localhost:1433/db".to_string(),
            client: None,
            statement_cache: StatementCache::default(),
            dirty: false,
            needs_cancel: Arc::new(AtomicBool::new(false)),
            poisoned: Arc::new(AtomicBool::new(false)),
        };

        let tx = SqlServerTransaction {
            connection: &mut conn,
            finished: false,
        };
        assert!(tx.commit().await.is_err());
        assert!(conn.dirty);
        assert!(conn.is_dirty());

        conn.dirty = false;
        let tx = SqlServerTransaction {
            connection: &mut conn,
            finished: false,
        };
        assert!(tx.rollback().await.is_err());
        assert!(conn.dirty);
        assert!(conn.is_dirty());

        conn.dirty = false;
        let tx = SqlServerTransaction {
            connection: &mut conn,
            finished: false,
        };
        drop(tx.commit());
        assert!(conn.dirty);
        assert!(conn.is_dirty());

        conn.dirty = false;
        let tx = SqlServerTransaction {
            connection: &mut conn,
            finished: false,
        };
        drop(tx.rollback());
        assert!(conn.dirty);
        assert!(conn.is_dirty());
    }

    #[expect(
        clippy::too_many_lines,
        reason = "cohesive unit test covering T-SQL placeholder rewriting and parameter validation"
    )]
    #[test]
    fn test_extract_at_params_rewrite_nulls_and_error_classification() -> Result<()> {
        // Param extraction ignores strings, quoted/bracketed identifiers, comments, and emails
        assert_eq!(
            extract_at_params(
                "SELECT '@P9', [@P8], \"@P7\" FROM t -- @P6\n /* @P5 */ WHERE a = @P2 AND b = @P1 AND c = @P1 AND mail = 'x@P4'"
            ),
            vec![1, 2]
        );
        assert_eq!(extract_at_params("SELECT 1"), Vec::<usize>::new());

        // build_params_decl uses inferred types and falls back to sql_variant
        let mut inferred = HashMap::new();
        inferred.insert("@P1".to_string(), "int".to_string());
        assert_eq!(
            build_params_decl(&[1, 2], &inferred),
            "@P1 int, @P2 sql_variant"
        );

        // Non-null params stay borrowed (zero alloc)
        let non_null = [ValueRef::I32(1), ValueRef::Str("x")];
        let (sql, indices) = rewrite_null_params("INSERT INTO t VALUES (@P1, @P2)", &non_null)?;
        assert!(matches!(sql, Cow::Borrowed(_)));
        assert!(indices.is_none());

        // Null params are rewritten to SQL NULL literal and remaining params renumbered
        let mixed = [
            ValueRef::I32(1),
            ValueRef::Null,
            ValueRef::Bytes(b"bin"),
            ValueRef::Null,
        ];
        let (sql, indices) = rewrite_null_params(
            "INSERT INTO t (id, b1, b2, b3) VALUES (@P1, @P2, @P3, @P4) -- @P2 '@P2'",
            &mixed,
        )?;
        assert_eq!(
            sql.as_ref(),
            "INSERT INTO t (id, b1, b2, b3) VALUES (@P1, NULL, @P2, NULL) -- @P2 '@P2'"
        );
        assert_eq!(indices, Some(vec![0, 2]));

        // T-SQL DECLARE local variables conflicting with bound @P1..@Pk are rejected rather than
        // generating broken sp_executesql batches (SQL Server Error 134), while non-conflicting
        // DECLARE variables and named EXEC args are preserved verbatim.
        assert!(
            rewrite_null_params(
                "DECLARE @p1 INT = 5; SELECT @p1, @P2",
                &[ValueRef::I32(9), ValueRef::Null],
            )
            .is_err()
        );
        assert!(
            prepare_tsql_for_params("DECLARE @p1 INT = 5; SELECT @p1, ?", &[ValueRef::I32(9)])
                .is_err()
        );
        let (decl_ok_sql, decl_ok_idx) =
            rewrite_null_params("DECLARE @p2 INT = 5; SELECT @P1, @p2", &[ValueRef::Null])?;
        assert_eq!(
            decl_ok_sql.as_ref(),
            "DECLARE @p2 INT = 5; SELECT NULL, @p2"
        );
        assert_eq!(decl_ok_idx, Some(vec![]));
        let (decl_q_sql, decl_q_idx) =
            prepare_tsql_for_params("DECLARE @p2 INT = 5; SELECT ?, @p2", &[ValueRef::I32(9)])?;
        assert_eq!(decl_q_sql.as_ref(), "DECLARE @p2 INT = 5; SELECT @P1, @p2");
        assert!(decl_q_idx.is_none());
        let (exec_sql, exec_idx) =
            rewrite_null_params("EXEC my_proc @p1 = 10, @p2 = @P1", &[ValueRef::Null])?;
        assert_eq!(exec_sql.as_ref(), "EXEC my_proc @p1 = 10, @p2 = NULL");
        assert_eq!(exec_idx, Some(vec![]));
        assert!(rewrite_null_params("SELECT @P1", &[ValueRef::I32(1), ValueRef::Null]).is_err());
        assert!(rewrite_null_params("SELECT 1", &[ValueRef::Null]).is_err());

        // Error classification: syntax/object/11529 errors are NOT swallowed
        assert!(!is_non_describable_metadata_code(102));
        assert!(!is_non_describable_metadata_code(156));
        assert!(!is_non_describable_metadata_code(208));
        assert!(!is_non_describable_metadata_code(137));
        assert!(!is_non_describable_metadata_code(11_529));
        // Metadata limitations (dynamic SQL 11514, temp table 11525) return empty schema
        assert!(is_non_describable_metadata_code(11_514));
        assert!(is_non_describable_metadata_code(11_525));

        // Pre-1970 fractional timestamp binds cleanly
        let pre1970: jiff::Timestamp = "1969-12-31T23:59:59.500Z".parse()?;
        let ts_param = ValueRef::Timestamp(pre1970);
        let mut query = Query::new("SELECT @P1");
        bind_tiberius_value(&mut query, &ts_param)?;
        assert_eq!(query.param_count(), 1);

        // Placeholder rewriting avoids token pasting when adjacent to identifier characters (MEDIUM-12)
        let (sql, indices) = prepare_tsql_for_params(
            "SELECT?FROM t WHERE x=?AND y=?",
            &[ValueRef::Null, ValueRef::Null, ValueRef::I32(1)],
        )?;
        assert_eq!(sql.as_ref(), "SELECT NULL FROM t WHERE x=NULL AND y=@P1");
        assert_eq!(indices, Some(vec![2]));

        let (sql2, _) = prepare_tsql_for_params("SELECT?", &[ValueRef::I32(1)])?;
        assert_eq!(sql2.as_ref(), "SELECT @P1");
        assert!(prepare_tsql_for_params("SELECT ?", &[ValueRef::I32(1), ValueRef::Null]).is_err());

        // Dirty/cancel/poisoned hygiene checks (HIGH-17)
        let conn = Connection {
            url: "sqlserver://localhost:1433/db".to_string(),
            client: None,
            statement_cache: StatementCache::default(),
            dirty: false,
            needs_cancel: Arc::new(AtomicBool::new(true)),
            poisoned: Arc::new(AtomicBool::new(false)),
        };
        assert!(conn.is_dirty());

        let mut poisoned_conn = Connection {
            url: "sqlserver://localhost:1433/db".to_string(),
            client: None,
            statement_cache: StatementCache::default(),
            dirty: false,
            needs_cancel: Arc::new(AtomicBool::new(false)),
            poisoned: Arc::new(AtomicBool::new(true)),
        };
        assert!(poisoned_conn.is_dirty());
        let rt = tokio::runtime::Builder::new_current_thread().build()?;
        assert!(rt.block_on(poisoned_conn.reset()).is_err());
        Ok(())
    }

    #[test]
    fn test_exec_delimited_and_variable_proc_names_preserve_named_args() -> Result<()> {
        let (sql, indices) =
            rewrite_null_params("EXEC [dbo].[my_proc] @p1 = @P1", &[ValueRef::Null])?;
        assert_eq!(sql.as_ref(), "EXEC [dbo].[my_proc] @p1 = NULL");
        assert_eq!(indices, Some(vec![]));

        let (sql, indices) = rewrite_null_params(
            "EXEC [dbo].[my_proc] @p1 = @P1, @p2 = @P2",
            &[ValueRef::Null, ValueRef::I32(42)],
        )?;
        assert_eq!(sql.as_ref(), "EXEC [dbo].[my_proc] @p1 = NULL, @p2 = @P1");
        assert_eq!(indices, Some(vec![1]));

        let (sql, indices) =
            rewrite_null_params(r#"EXEC "dbo"."my_proc" @p1 = @P1"#, &[ValueRef::Null])?;
        assert_eq!(sql.as_ref(), r#"EXEC "dbo"."my_proc" @p1 = NULL"#);
        assert_eq!(indices, Some(vec![]));

        let (sql, indices) = rewrite_null_params("EXEC @proc_var @p1 = @P1", &[ValueRef::Null])?;
        assert_eq!(sql.as_ref(), "EXEC @proc_var @p1 = NULL");
        assert_eq!(indices, Some(vec![]));

        let (sql, indices) =
            rewrite_null_params("EXEC @ret = [dbo].[my_proc] @p1 = @P1", &[ValueRef::Null])?;
        assert_eq!(sql.as_ref(), "EXEC @ret = [dbo].[my_proc] @p1 = NULL");
        assert_eq!(indices, Some(vec![]));

        let (sql, indices) =
            rewrite_null_params("EXEC @ret = @proc_var @p1 = @P1", &[ValueRef::Null])?;
        assert_eq!(sql.as_ref(), "EXEC @ret = @proc_var @p1 = NULL");
        assert_eq!(indices, Some(vec![]));

        assert_eq!(extract_at_params("EXEC [dbo].[my_proc] @p2 = @P1"), vec![1]);
        assert_eq!(
            extract_at_params(r#"EXEC "dbo"."my_proc" @p2 = @P1"#),
            vec![1]
        );
        assert_eq!(extract_at_params("EXEC @proc_var @p2 = @P1"), vec![1]);
        Ok(())
    }
}
