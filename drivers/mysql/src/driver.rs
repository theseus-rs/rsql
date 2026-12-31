use crate::metadata;
use crate::results::{MySqlColKind, MySqlQueryResult, build_schema_and_decoders};
use futures_util::TryStreamExt;
use rsql_driver::{
    BoxFuture, DynConnectionRef, DynTransaction, Error, Metadata, Result, ResultSchema, Statement,
    StatementCache, Transaction, TypedConnection, TypedDriver, TypedTransaction, ValueRef,
    may_invalidate_schema, redact_url, temporal, validate_savepoint_name,
};
use sqlparser::dialect::{Dialect, MySqlDialect};
use sqlx::mysql::{MySqlArguments, MySqlConnectOptions};
use sqlx::{
    Arguments, AssertSqlSafe, Connection as SqlxConnection, Executor, MySql, MySqlConnection,
    Row as SqlxRow, SqlSafeStr, SqlStr, Statement as SqlxStatement,
};
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;
use url::Url;

#[derive(Clone, Debug)]
struct CachedMySqlStatement {
    sql: SqlStr,
    schema: Arc<ResultSchema>,
    decoders: Arc<[MySqlColKind]>,
}

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "mysql"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        let password = parsed_url.password().map(ToString::to_string);
        Connection::new(url, password).await
    }
}

rsql_driver::impl_dyn_driver!(Driver);

pub struct Connection {
    url: String,
    inner: Option<MySqlConnection>,
    statement_cache: StatementCache<String, CachedMySqlStatement>,
    dirty: bool,
    tx_desync: bool,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .field("dirty", &self.dirty)
            .finish_non_exhaustive()
    }
}

/// Driver-native `MySQL` transaction wrapping `sqlx::Transaction<'c, sqlx::MySql>`.
///
/// Dropping a [`MySqlTransaction`] without calling [`commit`](TypedTransaction::commit) or
/// [`rollback`](TypedTransaction::rollback) queues an automatic rollback on the underlying
/// `sqlx::MySqlConnection` and synchronously marks the parent [`Connection`] dirty so
/// [`PooledConnection`](rsql_driver::PooledConnection) completes cleanup or evicts it on return.
#[derive(Debug)]
pub struct MySqlTransaction<'c> {
    tx: Option<sqlx::Transaction<'c, MySql>>,
    statement_cache: &'c mut StatementCache<String, CachedMySqlStatement>,
    dirty: &'c mut bool,
    tx_desync: &'c mut bool,
    finished: bool,
}

impl Drop for MySqlTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            *self.dirty = true;
            if self.tx.is_none() {
                *self.tx_desync = true;
            }
            self.statement_cache.clear();
        }
    }
}

impl<'c> MySqlTransaction<'c> {
    fn conn_mut(&mut self) -> Result<&mut MySqlConnection> {
        self.tx
            .as_deref_mut()
            .ok_or_else(|| Error::connection("MySQL transaction is already finished"))
    }

    fn conn_and_cache(
        &mut self,
    ) -> Result<(
        &mut MySqlConnection,
        &mut StatementCache<String, CachedMySqlStatement>,
    )> {
        let conn = self
            .tx
            .as_deref_mut()
            .ok_or_else(|| Error::connection("MySQL transaction is already finished"))?;
        Ok((conn, self.statement_cache))
    }

    fn take_tx(&mut self) -> Result<sqlx::Transaction<'c, MySql>> {
        self.tx
            .take()
            .ok_or_else(|| Error::connection("MySQL transaction is already finished"))
    }

    async fn exec_raw(&mut self, sql: &str) -> Result<u64> {
        let conn = self.conn_mut()?;
        let res = sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(conn)
            .await
            .map_err(map_sqlx_error)?;
        Ok(res.rows_affected())
    }
}

impl TypedTransaction for MySqlTransaction<'_> {
    type QueryResult<'t>
        = MySqlQueryResult<'t>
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
        let (sql_str, invalidates) = if let Some(cached) = self.statement_cache.get(sql) {
            (cached.sql.clone(), false)
        } else {
            let invalidates = may_invalidate_schema(sql);
            if invalidates {
                self.statement_cache.clear();
            }
            (AssertSqlSafe(sql).into_sql_str(), invalidates)
        };
        let args = bind_mysql_params(params)?;
        let conn = self.conn_mut()?;
        execute_on_conn(conn, sql, sql_str, args, !params.is_empty(), invalidates).await
    }

    async fn query_refs<'t, 'p>(
        &'t mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'t>>
    where
        't: 'p,
    {
        let cached = self.statement_cache.get(sql).cloned();
        let (sql_str, meta, persistent) = if let Some(entry) = cached {
            (entry.sql, Some((entry.schema, entry.decoders)), true)
        } else {
            let invalidates = may_invalidate_schema(sql);
            if invalidates {
                self.statement_cache.clear();
            }
            (AssertSqlSafe(sql).into_sql_str(), None, !invalidates)
        };
        let (conn, cache) = self.conn_and_cache()?;
        query_on_conn(conn, cache, Some(sql), sql_str, params, meta, persistent).await
    }

    async fn prepare<'t, 'p>(&'t mut self, sql: &'p str) -> Result<Statement>
    where
        't: 'p,
    {
        if let Some(cached) = self.statement_cache.get(sql) {
            return Ok(Statement::new(sql, Arc::clone(&cached.schema)));
        }

        let invalidates = may_invalidate_schema(sql);
        if invalidates {
            self.statement_cache.clear();
        }
        let sql_str = AssertSqlSafe(sql).into_sql_str();
        let conn = self.conn_mut()?;
        let desc = conn
            .describe(sql_str.clone())
            .await
            .map_err(map_sqlx_error)?;
        let (schema, decoders) = build_schema_and_decoders(desc.columns(), Some(&desc.nullable));

        if invalidates {
            conn.clear_cached_statements()
                .await
                .map_err(map_sqlx_error)?;
        } else {
            self.statement_cache.insert(
                sql.to_string(),
                CachedMySqlStatement {
                    sql: sql_str,
                    schema: Arc::clone(&schema),
                    decoders,
                },
            );
        }

        Ok(Statement::new(sql, schema))
    }

    async fn execute_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        't: 'p,
    {
        self.execute_refs(stmt.effective_sql(), params).await
    }

    async fn query_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'t>>
    where
        't: 'p,
    {
        let effective = stmt.effective_sql();
        let cached = self.statement_cache.get(effective).cloned();
        let (sql_str, meta, persistent) = if let Some(entry) = cached {
            (entry.sql, Some((entry.schema, entry.decoders)), true)
        } else {
            let invalidates = may_invalidate_schema(effective);
            if invalidates {
                self.statement_cache.clear();
            }
            let meta = if invalidates || stmt.schema().is_empty() {
                None
            } else {
                Some((Arc::clone(stmt.schema()), Arc::from([])))
            };
            (AssertSqlSafe(effective).into_sql_str(), meta, !invalidates)
        };
        let (conn, cache) = self.conn_and_cache()?;
        query_on_conn(
            conn,
            cache,
            Some(effective),
            sql_str,
            params,
            meta,
            persistent,
        )
        .await
    }

    async fn savepoint<'t, 'p>(&'t mut self, name: &'p str) -> Result<()>
    where
        't: 'p,
    {
        validate_savepoint_name(name)?;
        let _ = self.exec_raw(&format!("SAVEPOINT {name}")).await?;
        Ok(())
    }

    async fn release_savepoint<'t, 'p>(&'t mut self, name: &'p str) -> Result<()>
    where
        't: 'p,
    {
        validate_savepoint_name(name)?;
        let _ = self.exec_raw(&format!("RELEASE SAVEPOINT {name}")).await?;
        Ok(())
    }

    async fn rollback_to_savepoint<'t, 'p>(&'t mut self, name: &'p str) -> Result<()>
    where
        't: 'p,
    {
        validate_savepoint_name(name)?;
        self.statement_cache.clear();
        let conn = self.conn_mut()?;
        conn.clear_cached_statements()
            .await
            .map_err(map_sqlx_error)?;
        let _ = self
            .exec_raw(&format!("ROLLBACK TO SAVEPOINT {name}"))
            .await?;
        Ok(())
    }

    async fn commit(mut self) -> Result<()> {
        self.statement_cache.clear();
        if let Some(conn) = self.tx.as_deref_mut()
            && conn.clear_cached_statements().await.is_err()
        {
            *self.dirty = true;
        }
        let tx = self.take_tx()?;
        if let Err(error) = tx.commit().await {
            *self.dirty = true;
            *self.tx_desync = true;
            self.finished = true;
            return Err(map_sqlx_error(error));
        }
        self.finished = true;
        Ok(())
    }

    async fn rollback(mut self) -> Result<()> {
        self.statement_cache.clear();
        if let Some(conn) = self.tx.as_deref_mut()
            && conn.clear_cached_statements().await.is_err()
        {
            *self.dirty = true;
        }
        let tx = self.take_tx()?;
        if let Err(error) = tx.rollback().await {
            *self.dirty = true;
            *self.tx_desync = true;
            self.finished = true;
            return Err(map_sqlx_error(error));
        }
        self.finished = true;
        Ok(())
    }
}

/// Returns `true` when `error` is MySQL `ER_UNSUPPORTED_PS` (error number 1295), indicating the
/// command cannot be prepared via `COM_STMT_PREPARE` (e.g. `BEGIN`, `SAVEPOINT`, `SHOW TABLES`,
/// `DESCRIBE`) and must execute through the text protocol (`COM_QUERY`).
fn is_mysql_unsupported_ps(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|db_err| db_err.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>())
        .is_some_and(|mysql_err| mysql_err.number() == 1295)
}

async fn execute_on_conn(
    conn: &mut MySqlConnection,
    sql: &str,
    sql_str: SqlStr,
    args: MySqlArguments,
    has_params: bool,
    invalidates: bool,
) -> Result<u64> {
    if invalidates {
        conn.clear_cached_statements()
            .await
            .map_err(map_sqlx_error)?;
        if !has_params {
            let res = sqlx::raw_sql(AssertSqlSafe(sql))
                .execute(conn)
                .await
                .map_err(map_sqlx_error)?;
            return Ok(res.rows_affected());
        }
    }
    match sqlx::query_with(sql_str, args)
        .persistent(!invalidates)
        .execute(&mut *conn)
        .await
    {
        Ok(res) => Ok(res.rows_affected()),
        Err(error) if !has_params && is_mysql_unsupported_ps(&error) => {
            let res = sqlx::raw_sql(AssertSqlSafe(sql))
                .execute(conn)
                .await
                .map_err(map_sqlx_error)?;
            Ok(res.rows_affected())
        }
        Err(error) => Err(map_sqlx_error(error)),
    }
}

async fn query_on_conn<'c>(
    conn: &'c mut MySqlConnection,
    cache: &mut StatementCache<String, CachedMySqlStatement>,
    cache_key: Option<&str>,
    sql: SqlStr,
    params: &[ValueRef<'_>],
    cached: Option<(Arc<ResultSchema>, Arc<[MySqlColKind]>)>,
    persistent: bool,
) -> Result<MySqlQueryResult<'c>> {
    if !persistent {
        conn.clear_cached_statements()
            .await
            .map_err(map_sqlx_error)?;
    }

    let args = bind_mysql_params(params)?;
    let prepared_meta = if cached.is_none() {
        match conn.prepare(sql.clone()).await {
            Ok(stmt) => {
                let meta = build_schema_and_decoders(stmt.columns(), None);
                if !persistent {
                    drop(conn.clear_cached_statements().await);
                }
                Some(meta)
            }
            Err(err) if params.is_empty() && is_mysql_unsupported_ps(&err) => {
                let mut stream = sqlx::raw_sql(sql).fetch(conn);
                let first_row = stream.try_next().await.map_err(map_sqlx_error)?;
                return if let Some(row) = first_row {
                    let (schema, decoders) = build_schema_and_decoders(row.columns(), None);
                    Ok(MySqlQueryResult::new(
                        schema,
                        decoders,
                        Some(row),
                        Some(stream),
                    ))
                } else {
                    Ok(MySqlQueryResult::new(
                        ResultSchema::empty(),
                        Arc::from([]),
                        None,
                        None,
                    ))
                };
            }
            Err(_) => None,
        }
    } else {
        None
    };
    let mut stream = sqlx::query_with(sql.clone(), args)
        .persistent(persistent)
        .fetch(conn);
    if persistent
        && cached.as_ref().is_some_and(|c| !c.1.is_empty())
        && let Some((schema, decoders)) = cached
    {
        return Ok(MySqlQueryResult::new(schema, decoders, None, Some(stream)));
    }
    let first_row = stream.try_next().await.map_err(map_sqlx_error)?;

    if let Some(row) = first_row {
        let (schema, decoders) = build_schema_and_decoders(row.columns(), None);
        if persistent
            && !decoders.is_empty()
            && let Some(key) = cache_key
        {
            cache.insert(
                key.to_string(),
                CachedMySqlStatement {
                    sql,
                    schema: Arc::clone(&schema),
                    decoders: Arc::clone(&decoders),
                },
            );
        }
        Ok(MySqlQueryResult::new(
            schema,
            decoders,
            Some(row),
            Some(stream),
        ))
    } else {
        let (schema, decoders) = cached
            .or(prepared_meta)
            .unwrap_or_else(|| (ResultSchema::empty(), Arc::from([])));
        if persistent
            && !decoders.is_empty()
            && let Some(key) = cache_key
        {
            cache.insert(
                key.to_string(),
                CachedMySqlStatement {
                    sql,
                    schema: Arc::clone(&schema),
                    decoders: Arc::clone(&decoders),
                },
            );
        }
        Ok(MySqlQueryResult::new(schema, decoders, None, None))
    }
}

#[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
fn ensure_rustls_crypto_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            #[cfg(feature = "tls-rustls-aws-lc-rs")]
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

fn canonicalize_mysql_sslmode(value: &str) -> Result<&'static str> {
    match value.to_ascii_lowercase().as_str() {
        "disabled" | "disable" => Ok("DISABLED"),
        "preferred" | "prefer" => Ok("PREFERRED"),
        "required" | "require" => Ok("REQUIRED"),
        "verify_ca" | "verify-ca" => Ok("VERIFY_CA"),
        "verify_identity" | "verify-identity" | "verify_full" | "verify-full" => {
            Ok("VERIFY_IDENTITY")
        }
        _ => Err(Error::invalid_url(format!(
            "Unsupported MySQL ssl-mode '{value}'; expected DISABLED, PREFERRED, REQUIRED, VERIFY_CA, or VERIFY_IDENTITY"
        ))),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "normalizes and validates all MySQL TLS query parameters together"
)]
fn normalize_sqlx_mysql_url(raw_url: &str) -> Result<String> {
    let mut parsed = Url::parse(raw_url).map_err(|error| Error::invalid_url(error.to_string()))?;
    if parsed.query().is_none() {
        return Ok(raw_url.to_string());
    }
    let mut ssl_mode: Option<&'static str> = None;
    let mut has_ssl_ca = false;
    let mut has_ssl_cert = false;
    let mut has_ssl_key = false;
    let mut kept: Vec<(String, String)> = Vec::new();

    for (k, v) in parsed.query_pairs() {
        let lower = k.to_ascii_lowercase();
        match lower.as_str() {
            "ssl-mode" | "sslmode" | "ssl_mode" => {
                ssl_mode = Some(canonicalize_mysql_sslmode(v.as_ref())?);
            }
            "ssl-ca" | "ssl_ca" | "sslca" | "sslrootcert" | "ssl-root-cert" => {
                if v.is_empty() {
                    return Err(Error::invalid_url("MySQL ssl-ca cannot be empty"));
                }
                has_ssl_ca = true;
                kept.push(("ssl-ca".to_string(), v.into_owned()));
            }
            "ssl-cert" | "ssl_cert" | "sslcert" => {
                if v.is_empty() {
                    return Err(Error::invalid_url("MySQL ssl-cert cannot be empty"));
                }
                has_ssl_cert = true;
                kept.push(("ssl-cert".to_string(), v.into_owned()));
            }
            "ssl-key" | "ssl_key" | "sslkey" => {
                if v.is_empty() {
                    return Err(Error::invalid_url("MySQL ssl-key cannot be empty"));
                }
                has_ssl_key = true;
                kept.push(("ssl-key".to_string(), v.into_owned()));
            }
            "tls-sni-servername" | "tls_sni_servername" => {
                if v.is_empty() {
                    return Err(Error::invalid_url(
                        "MySQL tls-sni-servername cannot be empty",
                    ));
                }
                kept.push(("tls-sni-servername".to_string(), v.into_owned()));
            }
            _ if lower.contains("ssl") || lower.contains("tls") => {
                return Err(Error::invalid_url(format!(
                    "Unsupported MySQL TLS parameter '{k}'; use ssl-mode, ssl-ca, ssl-cert, ssl-key, or tls-sni-servername"
                )));
            }
            _ => kept.push((k.into_owned(), v.into_owned())),
        }
    }

    if has_ssl_cert != has_ssl_key {
        return Err(Error::invalid_url(
            "MySQL ssl-cert and ssl-key must both be specified together",
        ));
    }
    let has_ssl_client_files = has_ssl_cert || has_ssl_key;

    if has_ssl_client_files {
        match ssl_mode {
            Some("DISABLED") => {
                return Err(Error::invalid_url(
                    "MySQL ssl-cert/ssl-key cannot be combined with ssl-mode=DISABLED",
                ));
            }
            None | Some("PREFERRED") => {
                ssl_mode = Some("REQUIRED");
            }
            Some(_) => {}
        }
    }

    if has_ssl_ca {
        match ssl_mode {
            Some("DISABLED") => {
                return Err(Error::invalid_url(
                    "MySQL ssl-ca cannot be combined with ssl-mode=DISABLED",
                ));
            }
            None | Some("PREFERRED" | "REQUIRED") => {
                ssl_mode = Some("VERIFY_CA");
            }
            Some(_) => {}
        }
    }

    #[cfg(not(any(
        feature = "tls-native-tls",
        feature = "tls-rustls-aws-lc-rs",
        feature = "tls-rustls-ring"
    )))]
    if has_ssl_ca
        || has_ssl_client_files
        || matches!(ssl_mode, Some("REQUIRED" | "VERIFY_CA" | "VERIFY_IDENTITY"))
    {
        return Err(Error::connection(
            "TLS options were specified for this MySQL connection, but rsql_driver_mysql was built without a tls-* feature",
        ));
    }
    #[cfg(any(
        feature = "tls-native-tls",
        feature = "tls-rustls-aws-lc-rs",
        feature = "tls-rustls-ring"
    ))]
    let _ = has_ssl_client_files;

    if let Some(mode) = ssl_mode {
        kept.push(("ssl-mode".to_string(), mode.to_string()));
    }

    parsed.set_query(None);
    if !kept.is_empty() {
        let mut pairs = parsed.query_pairs_mut();
        for (k, v) in kept {
            pairs.append_pair(&k, &v);
        }
    }
    Ok(parsed.into())
}

impl Connection {
    /// Creates a new connection to the `MySQL` database.
    ///
    /// # Errors
    /// Returns an error if the connection to the database fails.
    pub async fn new(url: &str, _password: Option<String>) -> Result<Self> {
        #[cfg(any(feature = "tls-rustls-aws-lc-rs", feature = "tls-rustls-ring"))]
        ensure_rustls_crypto_provider();

        let normalized_url = normalize_sqlx_mysql_url(url)?;
        let options =
            MySqlConnectOptions::from_str(&normalized_url).map_err(Error::connection_from)?;
        let connection = MySqlConnection::connect_with(&options)
            .await
            .map_err(Error::connection_from)?;

        Ok(Self {
            url: url.to_string(),
            inner: Some(connection),
            statement_cache: StatementCache::default(),
            dirty: false,
            tx_desync: false,
        })
    }

    /// Starts a zero-boxing driver-native [`MySqlTransaction`] backed by `sqlx::Transaction`.
    ///
    /// # Errors
    /// Returns an error if the connection is closed or starting the transaction fails.
    pub async fn begin_transaction(&mut self) -> Result<MySqlTransaction<'_>> {
        let conn = self
            .inner
            .as_mut()
            .ok_or_else(|| Error::connection("MySQL connection is closed"))?;
        let tx = conn.begin().await.map_err(map_sqlx_error)?;
        Ok(MySqlTransaction {
            tx: Some(tx),
            statement_cache: &mut self.statement_cache,
            dirty: &mut self.dirty,
            tx_desync: &mut self.tx_desync,
            finished: false,
        })
    }

    fn conn_mut(&mut self) -> Result<&mut MySqlConnection> {
        self.inner
            .as_mut()
            .ok_or_else(|| Error::connection("MySQL connection is closed"))
    }

    /// Executes `sql` and returns a streaming [`MySqlQueryResult`].
    ///
    /// When `cached` provides pre-resolved column metadata from `prepare`, the stream is returned
    /// immediately without awaiting the first row; any runtime SQL error on the first row surfaces
    /// on the first `QueryResult::poll_advance` / `next()` call rather than from `query*()`.
    async fn query_internal<'c>(
        &'c mut self,
        cache_key: Option<&str>,
        sql: SqlStr,
        params: &[ValueRef<'_>],
        cached: Option<(Arc<ResultSchema>, Arc<[MySqlColKind]>)>,
        persistent: bool,
    ) -> Result<MySqlQueryResult<'c>> {
        let conn = self
            .inner
            .as_mut()
            .ok_or_else(|| Error::connection("MySQL connection is closed"))?;
        query_on_conn(
            conn,
            &mut self.statement_cache,
            cache_key,
            sql,
            params,
            cached,
            persistent,
        )
        .await
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = MySqlQueryResult<'c>;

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
        let (sql_str, invalidates) = if let Some(cached) = self.statement_cache.get(sql) {
            (cached.sql.clone(), false)
        } else {
            let invalidates = may_invalidate_schema(sql);
            if invalidates {
                self.statement_cache.clear();
            }
            (AssertSqlSafe(sql).into_sql_str(), invalidates)
        };
        let args = bind_mysql_params(params)?;
        let conn = self.conn_mut()?;
        execute_on_conn(conn, sql, sql_str, args, !params.is_empty(), invalidates).await
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let cached = self.statement_cache.get(sql).cloned();
        let (sql_str, meta, persistent) = if let Some(entry) = cached {
            (entry.sql, Some((entry.schema, entry.decoders)), true)
        } else {
            let invalidates = may_invalidate_schema(sql);
            if invalidates {
                self.statement_cache.clear();
            }
            (AssertSqlSafe(sql).into_sql_str(), None, !invalidates)
        };
        self.query_internal(Some(sql), sql_str, params, meta, persistent)
            .await
    }

    async fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> Result<Statement>
    where
        'c: 'p,
    {
        if let Some(cached) = self.statement_cache.get(sql) {
            return Ok(Statement::new(sql, Arc::clone(&cached.schema)));
        }

        let invalidates = may_invalidate_schema(sql);
        if invalidates {
            self.statement_cache.clear();
        }
        let sql_str = AssertSqlSafe(sql).into_sql_str();
        let conn = self.conn_mut()?;
        let desc = conn
            .describe(sql_str.clone())
            .await
            .map_err(map_sqlx_error)?;
        let (schema, decoders) = build_schema_and_decoders(desc.columns(), Some(&desc.nullable));

        if invalidates {
            conn.clear_cached_statements()
                .await
                .map_err(map_sqlx_error)?;
        } else {
            self.statement_cache.insert(
                sql.to_string(),
                CachedMySqlStatement {
                    sql: sql_str,
                    schema: Arc::clone(&schema),
                    decoders,
                },
            );
        }

        Ok(Statement::new(sql, schema))
    }

    async fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        'c: 'p,
    {
        self.execute_refs(stmt.effective_sql(), params).await
    }

    async fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let effective = stmt.effective_sql();
        let cached = self.statement_cache.get(effective).cloned();
        let (sql_str, meta, persistent) = if let Some(entry) = cached {
            (entry.sql, Some((entry.schema, entry.decoders)), true)
        } else {
            let invalidates = may_invalidate_schema(effective);
            if invalidates {
                self.statement_cache.clear();
            }
            let meta = if invalidates || stmt.schema().is_empty() {
                None
            } else {
                Some((Arc::clone(stmt.schema()), Arc::from([])))
            };
            (AssertSqlSafe(effective).into_sql_str(), meta, !invalidates)
        };
        self.query_internal(Some(effective), sql_str, params, meta, persistent)
            .await
    }

    async fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> Result<u64>
    where
        'c: 'p,
    {
        self.statement_cache.clear();
        let conn = self.conn_mut()?;
        conn.clear_cached_statements()
            .await
            .map_err(map_sqlx_error)?;
        let res = sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(conn)
            .await
            .map_err(map_sqlx_error)?;
        Ok(res.rows_affected())
    }

    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        Box::pin(async move {
            let tx = self.begin_transaction().await?;
            Ok(Box::new(DynTransaction::new(tx)) as Box<dyn Transaction + 'c>)
        })
    }

    fn is_dirty(&self) -> bool {
        self.dirty || self.tx_desync || self.inner.is_none()
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    async fn reset(&mut self) -> Result<()> {
        self.statement_cache.clear();
        if self.tx_desync {
            return Err(Error::connection(
                "MySQL transaction state is desynchronized; evicting connection",
            ));
        }
        let conn = self.conn_mut()?;
        conn.flush().await.map_err(map_sqlx_error)?;
        conn.clear_cached_statements()
            .await
            .map_err(map_sqlx_error)?;
        sqlx::raw_sql("ROLLBACK")
            .execute(&mut *conn)
            .await
            .map_err(map_sqlx_error)?;
        conn.ping().await.map_err(map_sqlx_error)?;
        self.dirty = false;
        Ok(())
    }

    async fn close(&mut self) -> Result<()> {
        if let Some(conn) = self.inner.take() {
            conn.close().await.map_err(Error::io_from)?;
        }
        Ok(())
    }

    async fn is_healthy(&mut self) -> bool {
        match &mut self.inner {
            Some(conn) => conn.ping().await.is_ok(),
            None => false,
        }
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = metadata::get_metadata(&mut DynConnectionRef(self)).await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(MySqlDialect {})
    }
}

pub(crate) fn map_sqlx_error(error: sqlx::Error) -> Error {
    match error {
        sqlx::Error::Database(db_err) => {
            let sqlstate = db_err.code().map(std::borrow::Cow::into_owned);
            let retryable = db_err
                .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
                .map_or_else(
                    || matches!(sqlstate.as_deref(), Some("40001" | "1205" | "1213")),
                    |mysql_err| matches!(mysql_err.number(), 1205 | 1213),
                );
            Error::query_with_state(db_err.message().to_string(), sqlstate, retryable)
        }
        sqlx::Error::Io(_) | sqlx::Error::Protocol(_) | sqlx::Error::Tls(_) => {
            Error::connection(error.to_string())
        }
        _ => Error::io(error.to_string()),
    }
}

fn bind_mysql_params(params: &[ValueRef<'_>]) -> Result<MySqlArguments> {
    let mut args = MySqlArguments::default();
    for value in params {
        let bind_res = match value {
            ValueRef::Null => args.add(None::<String>),
            ValueRef::Bool(v) => args.add(*v),
            ValueRef::I8(v) => args.add(*v),
            ValueRef::I16(v) => args.add(*v),
            ValueRef::I32(v) => args.add(*v),
            ValueRef::I64(v) => args.add(*v),
            ValueRef::U8(v) => args.add(*v),
            ValueRef::U16(v) => args.add(*v),
            ValueRef::U32(v) => args.add(*v),
            ValueRef::U64(v) => args.add(*v),
            ValueRef::F32(v) => args.add(*v),
            ValueRef::F64(v) => args.add(*v),
            ValueRef::Str(v) | ValueRef::Json(v) => args.add(*v),
            ValueRef::Bytes(v) => args.add(*v),
            ValueRef::Decimal(v) => args.add(*v),
            ValueRef::Date(v) => {
                let year = i32::from(v.year());
                if !(0..=9999).contains(&year) {
                    return Err(Error::conversion(format!(
                        "date year {year} out of MySQL range (0..=9999): {v}"
                    )));
                }
                args.add(temporal::date(*v)?)
            }
            ValueRef::Time(v) => args.add(temporal::time(*v)?),
            ValueRef::DateTime(v) => {
                let year = i32::from(v.year());
                if !(0..=9999).contains(&year) {
                    return Err(Error::conversion(format!(
                        "datetime year {year} out of MySQL range (0..=9999): {v}"
                    )));
                }
                args.add(temporal::datetime(*v)?)
            }
            ValueRef::Timestamp(ts) => args.add(temporal::timestamp(*ts)?),
            ValueRef::Map(_) | ValueRef::Array(_) => {
                let json = serde_json::to_string(value).map_err(|error| {
                    Error::conversion(format!("invalid JSON parameter: {error}"))
                })?;
                args.add(json)
            }
            other => args.add(other.to_string()),
        };
        bind_res.map_err(Error::io_from)?;
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{Driver as DynDriverTrait, ErrorKind as RsqlErrorKind, Value};
    use sqlx::error::{DatabaseError, ErrorKind};
    use std::borrow::Cow;
    use std::error::Error as StdError;
    use std::fmt;

    #[derive(Debug)]
    struct MockDbError {
        message: String,
        code: Option<String>,
    }

    impl fmt::Display for MockDbError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.message)
        }
    }

    impl StdError for MockDbError {}

    impl DatabaseError for MockDbError {
        fn message(&self) -> &str {
            &self.message
        }

        fn code(&self) -> Option<Cow<'_, str>> {
            self.code.as_deref().map(Cow::Borrowed)
        }

        fn as_error(&self) -> &(dyn StdError + Send + Sync + 'static) {
            self
        }

        fn as_error_mut(&mut self) -> &mut (dyn StdError + Send + Sync + 'static) {
            self
        }

        fn into_error(self: Box<Self>) -> Box<dyn StdError + Send + Sync + 'static> {
            self
        }

        fn kind(&self) -> ErrorKind {
            ErrorKind::Other
        }
    }

    fn closed_connection() -> Connection {
        Connection {
            url: "mysql://user:supersecret@localhost:3306/testdb".to_string(),
            inner: None,
            statement_cache: StatementCache::default(),
            dirty: false,
            tx_desync: false,
        }
    }

    #[test]
    fn test_connection_debug_redacts_password_and_pre1970_timestamp() -> Result<()> {
        let conn = closed_connection();
        let debug = format!("{conn:?}");
        assert!(debug.contains("Connection"));
        assert!(!debug.contains("supersecret"));

        let pre1970 = jiff::Timestamp::from_str("1969-12-31T23:59:59.500Z")?;
        let _args = bind_mysql_params(&[ValueRef::Timestamp(pre1970)])?;
        Ok(())
    }

    #[test]
    fn test_driver_identifier_and_debug() {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "mysql");
        assert_eq!(DynDriverTrait::identifier(&driver), "mysql");
        assert_eq!(format!("{driver:?}"), "Driver");
    }

    #[tokio::test]
    async fn test_connect_invalid_and_unreachable_urls() {
        let driver = Driver;
        assert!(matches!(
            TypedDriver::connect(&driver, "not a valid url")
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            DynDriverTrait::connect(&driver, "not a valid url")
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::InvalidUrl(_))
        ));
        // Valid URL syntax but invalid scheme for MySqlConnectOptions::from_str
        assert!(matches!(
            Connection::new("http://localhost:3306/db", None)
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
        // Valid MySQL URL connecting to closed local port triggers connect_with error
        assert!(matches!(
            TypedDriver::connect(&driver, "mysql://root:pw@127.0.0.1:1/db")
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
    }

    #[test]
    fn test_map_sqlx_error_variants() {
        let mut sample = MockDbError {
            message: "msg".to_string(),
            code: None,
        };
        assert_eq!(format!("{sample}"), "msg");
        assert_eq!(sample.kind(), ErrorKind::Other);
        assert_eq!(sample.as_error().to_string(), "msg");
        assert_eq!(sample.as_error_mut().to_string(), "msg");
        assert_eq!(Box::new(sample).into_error().to_string(), "msg");

        let retryable_40001 = sqlx::Error::Database(Box::new(MockDbError {
            message: "deadlock".to_string(),
            code: Some("40001".to_string()),
        }));
        let mapped = map_sqlx_error(retryable_40001);
        assert!(mapped.is_retryable());
        assert_eq!(mapped.sqlstate(), Some("40001"));
        assert_eq!(mapped.to_string(), "deadlock");

        // Generic HY000 errors must NOT be blindly marked retryable; only specific transient
        // MySQL vendor codes like 1205 (lock wait timeout) and 1213 (deadlock) are retryable.
        let non_retryable_hy000 = sqlx::Error::Database(Box::new(MockDbError {
            message: "general error".to_string(),
            code: Some("HY000".to_string()),
        }));
        assert!(!map_sqlx_error(non_retryable_hy000).is_retryable());

        let retryable_1205 = sqlx::Error::Database(Box::new(MockDbError {
            message: "Lock wait timeout exceeded".to_string(),
            code: Some("1205".to_string()),
        }));
        assert!(map_sqlx_error(retryable_1205).is_retryable());

        let retryable_1213 = sqlx::Error::Database(Box::new(MockDbError {
            message: "Deadlock found when trying to get lock".to_string(),
            code: Some("1213".to_string()),
        }));
        assert!(map_sqlx_error(retryable_1213).is_retryable());

        let non_retryable = sqlx::Error::Database(Box::new(MockDbError {
            message: "table not found".to_string(),
            code: Some("42S02".to_string()),
        }));
        let mapped = map_sqlx_error(non_retryable);
        assert!(!mapped.is_retryable());
        assert_eq!(mapped.sqlstate(), Some("42S02"));

        let no_code = sqlx::Error::Database(Box::new(MockDbError {
            message: "unknown".to_string(),
            code: None,
        }));
        let mapped = map_sqlx_error(no_code);
        assert!(!mapped.is_retryable());
        assert_eq!(mapped.sqlstate(), None);

        let io_err = sqlx::Error::Io(std::io::Error::other("broken pipe"));
        assert!(matches!(
            map_sqlx_error(io_err).kind(),
            RsqlErrorKind::Connection(_)
        ));

        let proto_err = sqlx::Error::Protocol("bad packet".to_string());
        assert!(matches!(
            map_sqlx_error(proto_err).kind(),
            RsqlErrorKind::Connection(_)
        ));

        let tls_err = sqlx::Error::Tls(Box::new(std::io::Error::other("tls failure")));
        assert!(matches!(
            map_sqlx_error(tls_err).kind(),
            RsqlErrorKind::Connection(_)
        ));

        let other_err = sqlx::Error::RowNotFound;
        assert!(matches!(
            map_sqlx_error(other_err).kind(),
            RsqlErrorKind::IoError(_)
        ));
    }

    #[test]
    fn test_bind_mysql_params_all_variants() -> Result<()> {
        let bytes = [1u8, 2, 3];
        let array_items = [Value::I32(1), Value::I32(2)];
        let json_map = Value::from(serde_json::json!({"k": 1}));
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
            ValueRef::Timestamp(jiff::tz::Offset::UTC.to_timestamp(jiff::civil::datetime(
                2024,
                6,
                15,
                12,
                34,
                56,
                789_000_000,
            ))?),
            ValueRef::Uuid(sqlx::types::Uuid::nil()),
            ValueRef::Array(&array_items),
            json_map.as_ref(),
        ];
        // Compound map keys cannot be serialized as JSON object keys.
        let invalid = Value::map([(Value::Array(vec![Value::I32(1)]), Value::Null)].into());
        let error = bind_mysql_params(&[invalid.as_ref()]).expect_err("invalid JSON key");
        assert!(error.to_string().contains("invalid JSON parameter"));
        let _args = bind_mysql_params(&params)?;
        Ok(())
    }

    #[tokio::test]
    async fn test_closed_connection_and_cache_paths() -> Result<()> {
        let mut conn = closed_connection();
        assert_eq!(conn.url(), "mysql://user:supersecret@localhost:3306/testdb");
        assert!(format!("{conn:?}").contains("Connection"));
        assert!(conn.dialect().is_delimited_identifier_start('`'));
        assert!(!conn.is_healthy().await);
        conn.close().await?;

        assert!(matches!(
            conn.execute_refs("SELECT 1", &[])
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.query_refs("SELECT 1", &[])
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.prepare("SELECT 1").await.map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.execute_batch("SELECT 1")
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.metadata().await.map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));

        let empty_stmt = Statement::new("SELECT 1", ResultSchema::empty());
        assert!(matches!(
            conn.execute_prepared_refs(&empty_stmt, &[])
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.query_prepared_refs(&empty_stmt, &[])
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));

        let non_empty_stmt = Statement::new("SELECT 2", ResultSchema::from_names(["x"]));
        assert!(matches!(
            conn.query_prepared_refs(&non_empty_stmt, &[])
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));

        let cached_schema = ResultSchema::from_names(["id"]);
        conn.statement_cache.insert(
            "SELECT id FROM t".to_string(),
            CachedMySqlStatement {
                sql: AssertSqlSafe("SELECT id FROM t").into_sql_str(),
                schema: Arc::clone(&cached_schema),
                decoders: Arc::from([MySqlColKind::I32]),
            },
        );

        let prepared = conn.prepare("SELECT id FROM t").await?;
        assert_eq!(prepared.schema().len(), 1);
        assert!(matches!(
            conn.execute_refs("SELECT id FROM t", &[])
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.query_refs("SELECT id FROM t", &[])
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.query_prepared_refs(&prepared, &[])
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
        assert!(!conn.dirty);
        assert!(conn.is_dirty());
        conn.mark_dirty();
        assert!(conn.dirty);
        assert!(conn.is_dirty());
        assert!(matches!(
            conn.begin().await.map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
        assert!(matches!(
            conn.reset().await.map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_invalidating_query_and_prepare_clear_statement_cache() {
        let seed = |conn: &mut Connection| {
            conn.statement_cache.insert(
                "SELECT id FROM t".to_string(),
                CachedMySqlStatement {
                    sql: AssertSqlSafe("SELECT id FROM t").into_sql_str(),
                    schema: ResultSchema::from_names(["id"]),
                    decoders: Arc::from([MySqlColKind::I32]),
                },
            );
        };

        let mut conn = closed_connection();
        seed(&mut conn);
        // Non-invalidating query miss preserves statement cache.
        assert!(conn.query_refs("SELECT 1", &[]).await.is_err());
        assert_eq!(conn.statement_cache.len(), 1);

        // Invalidating query_refs clears statement cache.
        assert!(
            conn.query_refs("ALTER TABLE t ADD COLUMN b INT", &[])
                .await
                .is_err()
        );
        assert!(conn.statement_cache.is_empty());

        // Invalidating query_prepared_refs clears statement cache.
        seed(&mut conn);
        let ddl_stmt = Statement::new("ROLLBACK", ResultSchema::empty());
        assert!(conn.query_prepared_refs(&ddl_stmt, &[]).await.is_err());
        assert!(conn.statement_cache.is_empty());

        // Invalidating prepare clears statement cache.
        seed(&mut conn);
        assert!(conn.prepare("EXPLAIN SELECT * FROM t").await.is_err());
        assert!(conn.statement_cache.is_empty());
    }

    #[test]
    fn test_finished_transaction_rejects_reuse() {
        let mut dirty = false;
        let mut tx_desync = false;
        let mut cache = StatementCache::new(1);
        let mut tx = MySqlTransaction {
            tx: None,
            statement_cache: &mut cache,
            dirty: &mut dirty,
            tx_desync: &mut tx_desync,
            finished: true,
        };
        assert!(tx.conn_mut().is_err());
        assert!(tx.conn_and_cache().is_err());
        assert!(tx.take_tx().is_err());
        drop(tx);
        assert!(!dirty);
        assert!(!tx_desync);
    }

    #[test]
    fn test_mysql_bind_rejects_out_of_range_dates() {
        let neg_date = jiff::civil::date(-5, 1, 1);
        let err =
            bind_mysql_params(&[ValueRef::Date(neg_date)]).expect_err("negative year must fail");
        assert!(matches!(err.kind(), RsqlErrorKind::ConversionError(_)));

        let neg_dt = jiff::civil::datetime(-1, 6, 15, 12, 0, 0, 0);
        let err = bind_mysql_params(&[ValueRef::DateTime(neg_dt)])
            .expect_err("negative year datetime fails");
        assert!(matches!(err.kind(), RsqlErrorKind::ConversionError(_)));

        let valid_date = jiff::civil::date(2025, 3, 15);
        assert!(bind_mysql_params(&[ValueRef::Date(valid_date)]).is_ok());
    }

    #[test]
    fn test_mysql_tls_url_normalization_and_hardening() -> Result<()> {
        let normalized = normalize_sqlx_mysql_url("mysql://u:p@host/db?SSL-MODE=verify_identity")?;
        assert!(normalized.contains("ssl-mode=VERIFY_IDENTITY"));

        let upgraded =
            normalize_sqlx_mysql_url("mysql://u:p@host/db?ssl_mode=REQUIRED&sslCa=/etc/ca.pem")?;
        assert!(upgraded.contains("ssl-mode=VERIFY_CA"));
        assert!(upgraded.contains("ssl-ca=%2Fetc%2Fca.pem"));

        assert!(normalize_sqlx_mysql_url("mysql://u:p@host/db?ssl=true").is_err());
        assert!(normalize_sqlx_mysql_url("mysql://u:p@host/db?tls=true").is_err());
        assert!(
            normalize_sqlx_mysql_url("mysql://u:p@host/db?ssl-mode=DISABLED&ssl-ca=/etc/ca.pem")
                .is_err()
        );
        // MEDIUM-11: allow tls-sni-servername, require ssl-cert/ssl-key pairing & TLS mode
        let sni = normalize_sqlx_mysql_url(
            "mysql://u:p@host/db?ssl-mode=VERIFY_IDENTITY&tls-sni-servername=db.example.com",
        )?;
        assert!(sni.contains("tls-sni-servername=db.example.com"));
        let mtls = normalize_sqlx_mysql_url("mysql://u:p@host/db?ssl-cert=/c.pem&ssl-key=/c.key")?;
        assert!(mtls.contains("ssl-mode=REQUIRED"));
        assert!(normalize_sqlx_mysql_url("mysql://u:p@host/db?ssl-cert=/c.pem").is_err());
        assert!(normalize_sqlx_mysql_url("mysql://u:p@host/db?ssl-key=/c.key").is_err());
        assert!(
            normalize_sqlx_mysql_url(
                "mysql://u:p@host/db?ssl-mode=DISABLED&ssl-cert=/c.pem&ssl-key=/c.key"
            )
            .is_err()
        );
        Ok(())
    }

    fn write_mysql_packet(
        stream: &mut std::net::TcpStream,
        seq: u8,
        payload: &[u8],
    ) -> std::io::Result<()> {
        use std::io::Write;
        let len = payload.len();
        #[expect(
            clippy::cast_possible_truncation,
            reason = "test MySQL wire packets are small (< 1 KiB)"
        )]
        let header = [
            (len & 0xff) as u8,
            ((len >> 8) & 0xff) as u8,
            ((len >> 16) & 0xff) as u8,
            seq,
        ];
        stream.write_all(&header)?;
        stream.write_all(payload)?;
        stream.flush()
    }

    fn read_mysql_packet(stream: &mut std::net::TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
        use std::io::Read;
        let mut header = [0u8; 4];
        stream.read_exact(&mut header)?;
        let len =
            usize::from(header[0]) | (usize::from(header[1]) << 8) | (usize::from(header[2]) << 16);
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload)?;
        Ok((header[3], payload))
    }

    type MockMySqlCommandLog = Vec<(u8, String)>;

    fn spawn_mock_mysql_unsupported_ps_server()
    -> std::io::Result<(u16, std::thread::JoinHandle<MockMySqlCommandLog>)> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let handle = std::thread::spawn(move || {
            let mut commands: Vec<(u8, String)> = Vec::new();
            let Ok((mut stream, _)) = listener.accept() else {
                return commands;
            };
            // Minimal MySQL 8.0 HandshakeV10 (protocol 41, secure connection, plugin auth).
            let mut handshake = Vec::new();
            handshake.push(10); // protocol version
            handshake.extend_from_slice(b"8.0.36-mock\0");
            handshake.extend_from_slice(&[1, 0, 0, 0]); // connection id
            handshake.extend_from_slice(b"12345678"); // auth-plugin-data-part-1
            handshake.push(0); // filler
            handshake.extend_from_slice(&[0x01, 0xa2]); // lower capability flags
            handshake.push(0x2d); // utf8mb4 charset
            handshake.extend_from_slice(&[0x02, 0x00]); // status flags (autocommit)
            handshake.extend_from_slice(&[0x08, 0x00]); // upper capability flags (CLIENT_PLUGIN_AUTH)
            handshake.push(21); // auth-plugin-data length
            handshake.extend_from_slice(&[0u8; 10]); // reserved
            handshake.extend_from_slice(b"123456789012\0"); // auth-plugin-data-part-2
            handshake.extend_from_slice(b"mysql_native_password\0");
            if write_mysql_packet(&mut stream, 0, &handshake).is_err() {
                return commands;
            }
            // Read HandshakeResponse41 and reply OK.
            if read_mysql_packet(&mut stream).is_err() {
                return commands;
            }
            let ok_pkt = [0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00];
            if write_mysql_packet(&mut stream, 2, &ok_pkt).is_err() {
                return commands;
            }
            let mut in_tx = false;
            while let Ok((seq, payload)) = read_mysql_packet(&mut stream) {
                let Some((&cmd, body)) = payload.split_first() else {
                    break;
                };
                if cmd == 0x01 {
                    // COM_QUIT
                    break;
                }
                let sql = String::from_utf8_lossy(body).into_owned();
                commands.push((cmd, sql.clone()));
                match cmd {
                    0x03 | 0x0e => {
                        // COM_QUERY or COM_PING -> OK (affected_rows = 3 for START TRANSACTION)
                        if cmd == 0x03 {
                            if sql.eq_ignore_ascii_case("BEGIN") {
                                in_tx = true;
                            } else if sql.eq_ignore_ascii_case("COMMIT")
                                || sql.eq_ignore_ascii_case("ROLLBACK")
                            {
                                in_tx = false;
                            }
                        }
                        let affected = if sql == "START TRANSACTION" { 3 } else { 0 };
                        let status_low = if in_tx { 0x03 } else { 0x02 };
                        let ok = [0x00, affected, 0x00, status_low, 0x00, 0x00, 0x00];
                        if write_mysql_packet(&mut stream, seq.wrapping_add(1), &ok).is_err() {
                            break;
                        }
                    }
                    0x16 => {
                        // COM_STMT_PREPARE -> ER_UNSUPPORTED_PS (1295 = 0x050f) for supported test
                        // commands, or ER_NO_SUCH_TABLE (1146 = 0x047a) otherwise.
                        let mut err = Vec::new();
                        err.push(0xff);
                        if matches!(
                            sql.as_str(),
                            "START TRANSACTION" | "SAVEPOINT sp_test" | "SHOW TABLES WHERE a = ?"
                        ) {
                            err.extend_from_slice(&[0x0f, 0x05]);
                            err.extend_from_slice(b"#HY000");
                            err.extend_from_slice(
                                b"This command is not supported in the prepared statement protocol yet",
                            );
                        } else {
                            err.extend_from_slice(&[0x7a, 0x04]);
                            err.extend_from_slice(b"#42S02");
                            err.extend_from_slice(b"Table does not exist");
                        }
                        if write_mysql_packet(&mut stream, seq.wrapping_add(1), &err).is_err() {
                            break;
                        }
                    }
                    _ => {
                        if write_mysql_packet(&mut stream, seq.wrapping_add(1), &ok_pkt).is_err() {
                            break;
                        }
                    }
                }
            }
            commands
        });
        Ok((port, handle))
    }

    #[tokio::test]
    async fn test_execute_refs_falls_back_to_text_protocol_on_er_unsupported_ps()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let (port, server) = spawn_mock_mysql_unsupported_ps_server()?;
        let url = format!("mysql://root@127.0.0.1:{port}/testdb?ssl-mode=DISABLED");
        let mut conn = Connection::new(&url, None).await?;

        // Connection::execute_refs falls back to COM_QUERY on ER_UNSUPPORTED_PS (1295) when
        // params are empty.
        let affected = conn.execute_refs("START TRANSACTION", &[]).await?;
        assert_eq!(affected, 3);

        // Non-empty params must NOT fall back to raw_sql on ER_UNSUPPORTED_PS.
        let param_err = conn
            .execute_refs("SHOW TABLES WHERE a = ?", &[ValueRef::I32(1)])
            .await
            .expect_err("parameterized ER_UNSUPPORTED_PS must fail");
        assert_eq!(param_err.sqlstate(), Some("HY000"));

        // Unrelated database errors (e.g. 1146 / 42S02) must NOT fall back to raw_sql.
        let missing_err = conn
            .execute_refs("DELETE FROM missing_table", &[])
            .await
            .expect_err("42S02 must fail without fallback");
        assert_eq!(missing_err.sqlstate(), Some("42S02"));

        // MySqlTransaction::execute_refs also falls back to COM_QUERY on ER_UNSUPPORTED_PS.
        let mut tx = conn.begin_transaction().await?;
        assert_eq!(tx.execute_refs("SAVEPOINT sp_test", &[]).await?, 0);
        tx.commit().await?;

        conn.close().await?;
        let recorded = server.join().expect("mock mysql server thread");
        assert!(
            recorded
                .iter()
                .any(|(cmd, sql)| *cmd == 0x03 && sql == "START TRANSACTION"),
            "expected COM_QUERY fallback for START TRANSACTION: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .any(|(cmd, sql)| *cmd == 0x03 && sql == "SAVEPOINT sp_test"),
            "expected COM_QUERY fallback for SAVEPOINT sp_test: {recorded:?}"
        );
        assert!(
            !recorded
                .iter()
                .any(|(cmd, sql)| *cmd == 0x03 && sql == "DELETE FROM missing_table"),
            "must not issue COM_QUERY fallback on 42S02: {recorded:?}"
        );
        assert!(
            !recorded
                .iter()
                .any(|(cmd, sql)| *cmd == 0x03 && sql == "SHOW TABLES WHERE a = ?"),
            "must not issue COM_QUERY fallback when params are non-empty: {recorded:?}"
        );
        Ok(())
    }
}
