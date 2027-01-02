use crate::metadata;
use crate::results::{SqliteDeclaredKind, SqliteQueryResult, build_schema_and_declared};
use file_type::FileType;
use futures_util::TryStreamExt;
use rsql_driver::{
    BoxFuture, DynConnectionRef, DynTransaction, Error, ErrorKind, Metadata, Result, ResultSchema,
    Statement, StatementCache, StatementMetadata, Transaction, TypedConnection, TypedDriver,
    TypedTransaction, UrlExtension, ValueRef, default_match_statement, may_invalidate_schema,
    redact_url,
};
use sqlparser::ast::Statement as SqlStatement;
use sqlparser::dialect::{Dialect, SQLiteDialect};
use sqlx::sqlite::{SqliteArguments, SqliteAutoVacuum, SqliteConnectOptions};
use sqlx::{
    Arguments, AssertSqlSafe, Connection as SqlxConnection, Executor, Row as SqlxRow, SqlSafeStr,
    SqlStr, Sqlite, SqliteConnection, Statement as SqlxStatement,
};
use std::fmt;
use std::sync::Arc;
use url::Url;

#[derive(Clone, Debug)]
struct CachedSqliteStatement {
    sql: SqlStr,
    schema: Arc<ResultSchema>,
    declared: Arc<[SqliteDeclaredKind]>,
}

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "sqlite"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        Connection::new(url).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        let media_types = file_type.media_types();
        media_types.contains(&"application/vnd.sqlite3")
            || media_types.contains(&"application/x-sqlite3")
    }
}

rsql_driver::impl_dyn_driver!(Driver);

pub struct Connection {
    url: String,
    inner: Option<SqliteConnection>,
    statement_cache: StatementCache<String, CachedSqliteStatement>,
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

/// Driver-native `SQLite` transaction wrapping `sqlx::Transaction<'c, sqlx::Sqlite>`.
///
/// Dropping a [`SqliteTransaction`] without calling [`commit`](TypedTransaction::commit) or
/// [`rollback`](TypedTransaction::rollback) queues an automatic rollback on the underlying
/// `sqlx::SqliteConnection` and synchronously marks the parent [`Connection`] dirty so
/// [`PooledConnection`](rsql_driver::PooledConnection) completes cleanup or evicts it on return.
#[derive(Debug)]
pub struct SqliteTransaction<'c> {
    tx: Option<sqlx::Transaction<'c, Sqlite>>,
    statement_cache: &'c mut StatementCache<String, CachedSqliteStatement>,
    dirty: &'c mut bool,
    tx_desync: &'c mut bool,
    finished: bool,
}

impl Drop for SqliteTransaction<'_> {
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

impl<'c> SqliteTransaction<'c> {
    fn conn_mut(&mut self) -> Result<&mut SqliteConnection> {
        self.tx
            .as_deref_mut()
            .ok_or_else(|| Error::connection("SQLite transaction is already finished"))
    }

    fn conn_and_cache(
        &mut self,
    ) -> Result<(
        &mut SqliteConnection,
        &mut StatementCache<String, CachedSqliteStatement>,
    )> {
        let conn = self
            .tx
            .as_deref_mut()
            .ok_or_else(|| Error::connection("SQLite transaction is already finished"))?;
        Ok((conn, self.statement_cache))
    }

    fn take_tx(&mut self) -> Result<sqlx::Transaction<'c, Sqlite>> {
        self.tx
            .take()
            .ok_or_else(|| Error::connection("SQLite transaction is already finished"))
    }
}

impl TypedTransaction for SqliteTransaction<'_> {
    type QueryResult<'t>
        = SqliteQueryResult<'t>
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
        let args = bind_sqlite_params(params)?;
        let conn = self.conn_mut()?;
        if invalidates {
            conn.clear_cached_statements()
                .await
                .map_err(map_sqlx_error)?;
        }
        let rows = sqlx::query_with(sql_str, args)
            .persistent(!invalidates)
            .execute(conn)
            .await
            .map_err(map_sqlx_error)?
            .rows_affected();
        Ok(rows)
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
            (entry.sql, Some((entry.schema, entry.declared)), true)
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
        let (schema, declared) = build_schema_and_declared(desc.columns(), Some(&desc.nullable));

        if invalidates {
            conn.clear_cached_statements()
                .await
                .map_err(map_sqlx_error)?;
        } else {
            self.statement_cache.insert(
                sql.to_string(),
                CachedSqliteStatement {
                    sql: sql_str,
                    schema: Arc::clone(&schema),
                    declared,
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
            (entry.sql, Some((entry.schema, entry.declared)), true)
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

async fn query_on_conn<'c>(
    conn: &'c mut SqliteConnection,
    cache: &mut StatementCache<String, CachedSqliteStatement>,
    cache_key: Option<&str>,
    sql: SqlStr,
    params: &[ValueRef<'_>],
    cached: Option<(Arc<ResultSchema>, Arc<[SqliteDeclaredKind]>)>,
    persistent: bool,
) -> Result<SqliteQueryResult<'c>> {
    let args = bind_sqlite_params(params)?;
    if !persistent {
        conn.clear_cached_statements()
            .await
            .map_err(map_sqlx_error)?;
    }
    let prepared_meta = if cached.is_none() {
        if let Ok(stmt) = conn.prepare(sql.clone()).await {
            let meta = build_schema_and_declared(stmt.columns(), None);
            if !persistent {
                drop(conn.clear_cached_statements().await);
            }
            Some(meta)
        } else {
            None
        }
    } else {
        None
    };
    let mut stream = sqlx::query_with(sql.clone(), args)
        .persistent(persistent)
        .fetch(conn);
    if persistent
        && cached.as_ref().is_some_and(|c| !c.1.is_empty())
        && let Some((schema, declared)) = cached
    {
        return Ok(SqliteQueryResult::new(schema, declared, None, Some(stream)));
    }
    let first_row = stream.try_next().await.map_err(map_sqlx_error)?;

    if let Some(row) = first_row {
        let (schema, declared) = build_schema_and_declared(row.columns(), None);
        if persistent
            && !declared.is_empty()
            && let Some(key) = cache_key
        {
            cache.insert(
                key.to_string(),
                CachedSqliteStatement {
                    sql,
                    schema: Arc::clone(&schema),
                    declared: Arc::clone(&declared),
                },
            );
        }
        Ok(SqliteQueryResult::new(
            schema,
            declared,
            Some(row),
            Some(stream),
        ))
    } else {
        let (schema, declared) = cached
            .or(prepared_meta)
            .unwrap_or_else(|| (ResultSchema::empty(), Arc::from([])));
        if persistent
            && !declared.is_empty()
            && let Some(key) = cache_key
        {
            cache.insert(
                key.to_string(),
                CachedSqliteStatement {
                    sql,
                    schema: Arc::clone(&schema),
                    declared: Arc::clone(&declared),
                },
            );
        }
        Ok(SqliteQueryResult::new(schema, declared, None, None))
    }
}

fn apply_sqlite_pragma_param(
    options: SqliteConnectOptions,
    key: &str,
    value: &str,
) -> Result<SqliteConnectOptions> {
    match key {
        "busy_timeout" => {
            let millis = value.parse::<u64>().map_err(|error| {
                Error::invalid_url(format!("invalid SQLite busy_timeout '{value}': {error}"))
            })?;
            let max_millis = u64::try_from(i32::MAX).unwrap_or(u64::MAX);
            if millis > max_millis {
                return Err(Error::invalid_url(format!(
                    "invalid SQLite busy_timeout '{value}': exceeds maximum of {max_millis} ms"
                )));
            }
            Ok(options.busy_timeout(std::time::Duration::from_millis(millis)))
        }
        "foreign_keys" | "recursive_triggers" | "query_only" => {
            let normalized = match value.to_ascii_lowercase().as_str() {
                "on" | "true" | "1" => "ON",
                "off" | "false" | "0" => "OFF",
                other => {
                    return Err(Error::invalid_url(format!(
                        "invalid SQLite {key} value '{other}'; expected on, off, true, false, 1, or 0"
                    )));
                }
            };
            Ok(options.pragma(key.to_string(), normalized))
        }
        "journal_mode" => {
            let normalized = match value.to_ascii_lowercase().as_str() {
                "delete" => "DELETE",
                "truncate" => "TRUNCATE",
                "persist" => "PERSIST",
                "memory" => "MEMORY",
                "wal" => "WAL",
                "off" => "OFF",
                other => {
                    return Err(Error::invalid_url(format!(
                        "invalid SQLite journal_mode '{other}'; expected delete, truncate, persist, memory, wal, or off"
                    )));
                }
            };
            Ok(options.pragma("journal_mode", normalized))
        }
        "synchronous" => {
            let normalized = match value.to_ascii_lowercase().as_str() {
                "off" | "0" => "OFF",
                "normal" | "1" => "NORMAL",
                "full" | "2" => "FULL",
                "extra" | "3" => "EXTRA",
                other => {
                    return Err(Error::invalid_url(format!(
                        "invalid SQLite synchronous value '{other}'; expected off, normal, full, extra, or 0..=3"
                    )));
                }
            };
            Ok(options.pragma("synchronous", normalized))
        }
        "temp_store" => {
            let normalized = match value.to_ascii_lowercase().as_str() {
                "default" | "0" => "DEFAULT",
                "file" | "1" => "FILE",
                "memory" | "2" => "MEMORY",
                other => {
                    return Err(Error::invalid_url(format!(
                        "invalid SQLite temp_store value '{other}'; expected default, file, memory, or 0..=2"
                    )));
                }
            };
            Ok(options.pragma("temp_store", normalized))
        }
        "locking_mode" => {
            let normalized = match value.to_ascii_lowercase().as_str() {
                "normal" => "NORMAL",
                "exclusive" => "EXCLUSIVE",
                other => {
                    return Err(Error::invalid_url(format!(
                        "invalid SQLite locking_mode '{other}'; expected normal or exclusive"
                    )));
                }
            };
            Ok(options.pragma("locking_mode", normalized))
        }
        "cache_size" | "mmap_size" => {
            let parsed = value.parse::<i64>().map_err(|error| {
                Error::invalid_url(format!("invalid SQLite {key} value '{value}': {error}"))
            })?;
            Ok(options.pragma(key.to_string(), parsed.to_string()))
        }
        other => Err(Error::invalid_url(format!(
            "unsupported SQLite query parameter '{other}'"
        ))),
    }
}

fn apply_sqlite_query_param(
    options: SqliteConnectOptions,
    key: &str,
    value: &str,
    explicit_mode: &mut bool,
    force_in_memory: &mut bool,
    read_only: &mut bool,
) -> Result<SqliteConnectOptions> {
    match key {
        "allow_unc" | "max_decompressed_bytes" => {
            // Handled by URL path validation / compressed-wrapper delegation; not a SQLite option.
            Ok(options)
        }
        "mode" => {
            *explicit_mode = true;
            match value {
                "ro" => {
                    *force_in_memory = false;
                    *read_only = true;
                    Ok(options.read_only(true).create_if_missing(false))
                }
                "rw" => {
                    *force_in_memory = false;
                    *read_only = false;
                    Ok(options.read_only(false).create_if_missing(false))
                }
                "rwc" => {
                    *force_in_memory = false;
                    *read_only = false;
                    Ok(options.read_only(false).create_if_missing(true))
                }
                "memory" => {
                    *force_in_memory = true;
                    *read_only = false;
                    Ok(options.read_only(false))
                }
                other => Err(Error::invalid_url(format!(
                    "invalid SQLite mode '{other}'; expected ro, rw, rwc, or memory"
                ))),
            }
        }
        "cache" => match value {
            "shared" => Ok(options.shared_cache(true)),
            "private" => Ok(options.shared_cache(false)),
            other => Err(Error::invalid_url(format!(
                "invalid SQLite cache '{other}'; expected shared or private"
            ))),
        },
        "immutable" => match value {
            "1" | "true" => Ok(options.immutable(true)),
            "0" | "false" => Ok(options.immutable(false)),
            other => Err(Error::invalid_url(format!(
                "invalid SQLite immutable value '{other}'; expected 0, 1, true, or false"
            ))),
        },
        "vfs" => {
            if value.is_empty() {
                return Err(Error::invalid_url("SQLite vfs parameter cannot be empty"));
            }
            Ok(options.vfs(value.to_string()))
        }
        other => apply_sqlite_pragma_param(options, other, value),
    }
}

fn encode_sqlite_uri_path(raw: &str) -> String {
    let mut encoded = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            '&' => encoded.push_str("%26"),
            _ => encoded.push(ch),
        }
    }
    encoded
}

impl Connection {
    #[expect(
        clippy::too_many_lines,
        reason = "URL option parsing, URI normalization, and connection establishment stay cohesive in one constructor"
    )]
    pub(crate) async fn new(url: &str) -> Result<Self> {
        let parsed_url = Url::parse(url)?;
        let mut options = SqliteConnectOptions::new()
            .auto_vacuum(SqliteAutoVacuum::None)
            .row_buffer_size(1024);

        let mut explicit_mode = false;
        let mut force_in_memory = false;
        let mut read_only = false;
        let mut shared_cache = false;
        let mut immutable = false;
        let mut vfs: Option<String> = None;
        for (key, value) in parsed_url.query_pairs() {
            if key == "cache" && value == "shared" {
                shared_cache = true;
            } else if key == "cache" && value == "private" {
                shared_cache = false;
            } else if key == "immutable" {
                immutable = matches!(value.as_ref(), "1" | "true");
            } else if key == "vfs" {
                vfs = Some(value.to_string());
            }
            options = apply_sqlite_query_param(
                options,
                key.as_ref(),
                value.as_ref(),
                &mut explicit_mode,
                &mut force_in_memory,
                &mut read_only,
            )?;
        }

        let resolved_file = match parsed_url.to_file() {
            Ok(path) => Some(path),
            Err(err) if matches!(err.kind(), ErrorKind::InvalidUrl(_)) => return Err(err),
            Err(_) => None,
        };

        if force_in_memory {
            let db_name = resolved_file
                .map(|path| path.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty());
            if let Some(name) = db_name {
                // SQLite requires a `file:` URI for named shared-cache in-memory databases; pass
                // all URI query params inline and clear `immutable`/`vfs` on `options` so sqlx's
                // `EstablishParams` does not double-wrap the `file:` URI.
                let cache_param = if shared_cache { "shared" } else { "private" };
                let mut uri = format!(
                    "file:{}?mode=memory&cache={cache_param}",
                    encode_sqlite_uri_path(&name)
                );
                if immutable {
                    uri.push_str("&immutable=1");
                }
                if let Some(vfs_name) = &vfs {
                    uri.push_str("&vfs=");
                    uri.push_str(&encode_sqlite_uri_path(vfs_name));
                }
                options = options.filename(uri).in_memory(true).immutable(false);
                if vfs.is_some() {
                    // Rebuild options without `vfs` field so sqlx preserves our raw `file:` URI.
                    let mut clean = SqliteConnectOptions::new()
                        .auto_vacuum(SqliteAutoVacuum::None)
                        .row_buffer_size(1024)
                        .in_memory(true)
                        .read_only(read_only)
                        .shared_cache(shared_cache);
                    for (key, value) in parsed_url.query_pairs() {
                        if !matches!(
                            key.as_ref(),
                            "allow_unc"
                                | "max_decompressed_bytes"
                                | "mode"
                                | "cache"
                                | "immutable"
                                | "vfs"
                        ) {
                            clean = apply_sqlite_pragma_param(clean, key.as_ref(), value.as_ref())?;
                        }
                    }
                    let mut final_uri = format!(
                        "file:{}?mode=memory&cache={cache_param}",
                        encode_sqlite_uri_path(&name)
                    );
                    if immutable {
                        final_uri.push_str("&immutable=1");
                    }
                    if let Some(vfs_name) = vfs {
                        final_uri.push_str("&vfs=");
                        final_uri.push_str(&encode_sqlite_uri_path(&vfs_name));
                    }
                    options = clean.filename(final_uri);
                }
            } else {
                options = options.in_memory(true);
            }
        } else if let Some(file_name) = resolved_file {
            let file_str = file_name.to_string_lossy();
            if file_str
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
                || file_str.contains(['?', '#'])
            {
                return Err(Error::invalid_url(
                    "SQLite file path cannot start with 'file:' or contain '?' or '#'",
                ));
            }
            options = options.filename(file_name);
            if !explicit_mode {
                options = options.create_if_missing(true);
            }
        } else {
            options = options.in_memory(true);
        }
        let connection = SqliteConnection::connect_with(&options)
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

    /// Starts a zero-boxing driver-native [`SqliteTransaction`] backed by `sqlx::Transaction`.
    ///
    /// # Errors
    /// Returns an error if the connection is closed or starting the transaction fails.
    pub async fn begin_transaction(&mut self) -> Result<SqliteTransaction<'_>> {
        let conn = self
            .inner
            .as_mut()
            .ok_or_else(|| Error::connection("SQLite connection is closed"))?;
        let tx = conn.begin().await.map_err(map_sqlx_error)?;
        Ok(SqliteTransaction {
            tx: Some(tx),
            statement_cache: &mut self.statement_cache,
            dirty: &mut self.dirty,
            tx_desync: &mut self.tx_desync,
            finished: false,
        })
    }

    fn conn_mut(&mut self) -> Result<&mut SqliteConnection> {
        self.inner
            .as_mut()
            .ok_or_else(|| Error::connection("SQLite connection is closed"))
    }

    /// Executes `sql`, skipping the initial row-0 prefetch when statement schema/decoders are
    /// already cached so repeated prepared queries avoid an extra async poll round-trip (any
    /// runtime SQL error on cached queries surfaces on the first `next()` call).
    async fn query_internal<'c>(
        &'c mut self,
        cache_key: Option<&str>,
        sql: SqlStr,
        params: &[ValueRef<'_>],
        cached: Option<(Arc<ResultSchema>, Arc<[SqliteDeclaredKind]>)>,
        persistent: bool,
    ) -> Result<SqliteQueryResult<'c>> {
        let conn = self
            .inner
            .as_mut()
            .ok_or_else(|| Error::connection("SQLite connection is closed"))?;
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
    type QueryResult<'c> = SqliteQueryResult<'c>;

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
        let args = bind_sqlite_params(params)?;
        let conn = self.conn_mut()?;
        if invalidates {
            conn.clear_cached_statements()
                .await
                .map_err(map_sqlx_error)?;
        }
        let rows = sqlx::query_with(sql_str, args)
            .persistent(!invalidates)
            .execute(conn)
            .await
            .map_err(map_sqlx_error)?
            .rows_affected();
        Ok(rows)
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
            (entry.sql, Some((entry.schema, entry.declared)), true)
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
        let (schema, declared) = build_schema_and_declared(desc.columns(), Some(&desc.nullable));

        if invalidates {
            conn.clear_cached_statements()
                .await
                .map_err(map_sqlx_error)?;
        } else {
            self.statement_cache.insert(
                sql.to_string(),
                CachedSqliteStatement {
                    sql: sql_str,
                    schema: Arc::clone(&schema),
                    declared,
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
            (entry.sql, Some((entry.schema, entry.declared)), true)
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
                "SQLite transaction state is desynchronized; evicting connection",
            ));
        }
        let conn = self.conn_mut()?;
        conn.flush().await.map_err(map_sqlx_error)?;
        conn.clear_cached_statements()
            .await
            .map_err(map_sqlx_error)?;
        if let Err(error) = sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await {
            let msg = error.to_string().to_ascii_lowercase();
            if !msg.contains("no transaction is active") {
                return Err(map_sqlx_error(error));
            }
        }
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
        Box::new(SQLiteDialect {})
    }

    fn match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        let default = default_match_statement(statement);
        match default {
            StatementMetadata::Unknown => match statement {
                // missing: DETACH DATABASE
                SqlStatement::CreateVirtualTable { .. } | SqlStatement::AttachDatabase { .. } => {
                    StatementMetadata::DDL
                }
                _ => StatementMetadata::Unknown,
            },
            other => other,
        }
    }
}

pub(crate) fn map_sqlx_error(error: sqlx::Error) -> Error {
    match error {
        sqlx::Error::Database(db_err) => {
            let code = db_err.code().map(std::borrow::Cow::into_owned);
            let retryable = matches!(code.as_deref(), Some("5" | "6"));
            Error::query_with_state(db_err.message().to_string(), code, retryable)
        }
        sqlx::Error::Io(_) | sqlx::Error::Protocol(_) => Error::connection(error.to_string()),
        _ => Error::io(error.to_string()),
    }
}

fn bind_sqlite_params(params: &[ValueRef<'_>]) -> Result<SqliteArguments> {
    let mut args = SqliteArguments::default();
    for value in params {
        let bind_res = match value {
            ValueRef::Null => args.add(None::<String>),
            ValueRef::Bool(v) => args.add(*v),
            ValueRef::I8(v) => args.add(i32::from(*v)),
            ValueRef::I16(v) => args.add(i32::from(*v)),
            ValueRef::I32(v) => args.add(*v),
            ValueRef::I64(v) => args.add(*v),
            ValueRef::U8(v) => args.add(i32::from(*v)),
            ValueRef::U16(v) => args.add(i32::from(*v)),
            ValueRef::U32(v) => args.add(i64::from(*v)),
            ValueRef::U64(v) => {
                let signed = i64::try_from(*v).map_err(|error| {
                    Error::conversion(format!(
                        "u64 parameter {v} exceeds SQLite i64::MAX: {error}"
                    ))
                })?;
                args.add(signed)
            }
            ValueRef::F32(v) => args.add(f64::from(*v)),
            ValueRef::F64(v) => args.add(*v),
            ValueRef::Str(v) | ValueRef::Json(v) => args.add(*v),
            ValueRef::Bytes(v) => args.add(*v),
            other => args.add(other.to_string()),
        };
        bind_res.map_err(Error::io_from)?;
    }
    Ok(args)
}

#[cfg(test)]
mod test {
    use crate::Driver;
    use rsql_driver::{
        ConnectionExt, Driver as _, ErrorKind as RsqlErrorKind, QueryResult, QueryResultExt,
        Result, Row, Value,
    };
    use rsql_driver_test_utils::dataset_url;

    const DATABASE_URL: &str = "sqlite://";

    #[tokio::test]
    async fn test_driver_connect() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;
        assert_eq!(DATABASE_URL, connection.url());
        assert!(connection.is_healthy().await);
        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_connection_interface() -> Result<()> {
        let database_url = dataset_url("sqlite", "users.sqlite3");
        let driver = Driver;
        let mut connection = driver.connect(&database_url).await?;

        let mut query_result = connection
            .query("SELECT id, name FROM users ORDER BY id", ())
            .await?;

        assert_eq!(
            query_result.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "name"]
        );
        let row = query_result.next().await?.expect("row 1");
        assert_eq!(
            row.to_owned_values()?,
            vec![Value::I64(1), Value::String("John Doe".to_string())]
        );
        let row = query_result.next().await?.expect("row 2");
        assert_eq!(
            row.to_owned_values()?,
            vec![Value::I64(2), Value::String("Jane Smith".to_string())]
        );
        assert!(query_result.next().await?.is_none());
        drop(query_result);

        connection.close().await?;
        Ok(())
    }

    /// Reference: <https://www.sqlite.org/datatype3.html>
    #[tokio::test]
    async fn test_table_data_types() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute(
                "CREATE TABLE t1(t TEXT, nu NUMERIC, i INTEGER, r REAL, no BLOB)",
                (),
            )
            .await?;

        let rows = connection
            .execute(
                "INSERT INTO t1 (t, nu, i, r, no) VALUES ('foo', 123, 456, 789.123, x'2a')",
                (),
            )
            .await?;
        assert_eq!(rows, 1);

        let mut query_result = connection
            .query("SELECT t, nu, i, r, no FROM t1", ())
            .await?;
        assert_eq!(
            query_result.schema().column_names().collect::<Vec<_>>(),
            vec!["t", "nu", "i", "r", "no"]
        );
        let row = query_result.next().await?.expect("row");
        assert_eq!(
            row.to_owned_values()?,
            vec![
                Value::String("foo".to_string()),
                Value::I8(123),
                Value::I64(456),
                Value::F64(789.123),
                Value::Bytes(vec![42])
            ]
        );
        assert!(query_result.next().await?.is_none());
        drop(query_result);
        connection.close().await?;
        Ok(())
    }

    async fn test_data_type(sql: &str) -> Result<Option<Value>> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;
        let mut query_result = connection.query(sql, ()).await?;

        assert_eq!(query_result.schema().len(), 1);

        let row = query_result.next().await?.expect("expected row");
        assert_eq!(row.len(), 1);
        let value = Some(row.get_ref(0)?.into_owned());

        assert!(query_result.next().await?.is_none());
        drop(query_result);

        connection.close().await?;
        Ok(value)
    }

    #[tokio::test]
    async fn test_data_type_bytes() -> Result<()> {
        assert_eq!(
            test_data_type("SELECT x'2a'").await?,
            Some(Value::Bytes(vec![42]))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_i8() -> Result<()> {
        assert_eq!(test_data_type("SELECT 127").await?, Some(Value::I8(127)));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_i16() -> Result<()> {
        assert_eq!(
            test_data_type("SELECT 32767").await?,
            Some(Value::I16(32_767))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_i32() -> Result<()> {
        assert_eq!(
            test_data_type("SELECT 2147483647").await?,
            Some(Value::I32(2_147_483_647))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_f64() -> Result<()> {
        assert_eq!(
            test_data_type("SELECT 12345.678").await?,
            Some(Value::F64(12_345.678))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_string() -> Result<()> {
        assert_eq!(
            test_data_type("SELECT 'foo'").await?,
            Some(Value::String("foo".to_string()))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_with_params() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute(
                "CREATE TABLE test_params (id INTEGER, name TEXT, score REAL, data BLOB)",
                (),
            )
            .await?;

        let blob = vec![1u8, 2, 3];
        let rows = connection
            .execute(
                "INSERT INTO test_params (id, name, score, data) VALUES (?, ?, ?, ?)",
                (1i64, "Alice", 95.5f64, &blob),
            )
            .await?;
        assert_eq!(rows, 1);

        let mut query_result = connection
            .query(
                "SELECT id, name, score, data FROM test_params WHERE id = ?",
                (1i64,),
            )
            .await?;

        assert_eq!(
            query_result.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "name", "score", "data"]
        );
        let row = query_result.next().await?.expect("row");
        assert_eq!(
            row.to_owned_values()?,
            vec![
                Value::I64(1),
                Value::String("Alice".to_string()),
                Value::F64(95.5),
                Value::Bytes(vec![1, 2, 3]),
            ]
        );
        assert!(query_result.next().await?.is_none());
        drop(query_result);

        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_query_with_string_param() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute("CREATE TABLE test_str (id INTEGER, name TEXT)", ())
            .await?;

        let _ = connection
            .execute(
                "INSERT INTO test_str (id, name) VALUES (?, ?)",
                (1i64, "Bob"),
            )
            .await?;
        let _ = connection
            .execute(
                "INSERT INTO test_str (id, name) VALUES (?, ?)",
                (2i64, "Alice"),
            )
            .await?;

        let mut query_result = connection
            .query("SELECT id, name FROM test_str WHERE name = ?", ("Alice",))
            .await?;

        let row = query_result.next().await?.expect("row");
        assert_eq!(
            row.to_owned_values()?,
            vec![Value::I64(2), Value::String("Alice".to_string())]
        );
        assert!(query_result.next().await?.is_none());
        drop(query_result);

        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_prepare_and_execute_batch() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute_batch(
                "CREATE TABLE items (id INTEGER, label TEXT); INSERT INTO items VALUES (1, 'one'), (2, 'two');",
            )
            .await?;

        let stmt = connection
            .prepare("SELECT id, label FROM items WHERE id = ?")
            .await?;
        assert_eq!(
            stmt.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "label"]
        );

        let mut res = connection.query_prepared(&stmt, (2i64,)).await?;
        let row = res.next().await?.expect("row");
        assert_eq!(
            row.to_owned_values()?,
            vec![Value::I64(2), Value::String("two".to_string())]
        );
        assert!(res.next().await?.is_none());
        drop(res);

        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_sqlite_driver_prepared_and_row_types() -> Result<()> {
        use super::*;
        use rsql_driver::Driver as DynDriverTrait;

        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "sqlite");
        assert_eq!(DynDriverTrait::identifier(&driver), "sqlite");
        assert_eq!(format!("{driver:?}"), "Driver");

        let sqlite_types = FileType::from_media_type("application/vnd.sqlite3");
        assert!(
            sqlite_types
                .iter()
                .any(|ft| TypedDriver::supports_file_type(&driver, ft))
        );
        let x_sqlite_types = FileType::from_media_type("application/x-sqlite3");
        for ft in x_sqlite_types {
            assert!(DynDriverTrait::supports_file_type(&driver, ft));
        }
        let text_ft = FileType::from_bytes(b"hello world");
        assert!(!TypedDriver::supports_file_type(&driver, text_ft));

        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        assert!(format!("{conn:?}").contains("Connection"));
        assert!(conn.is_healthy().await);

        let _ = conn
            .execute_batch(
                "CREATE TABLE typed (id INTEGER, f REAL, b BOOLEAN, t TEXT, raw BLOB, dyn NUMERIC);
                 INSERT INTO typed VALUES (1, 1.5, 1, 'a', x'0102', 5000000000),
                                          (2, NULL, NULL, NULL, NULL, NULL);",
            )
            .await?;

        let ins = conn
            .prepare("INSERT INTO typed (id, t) VALUES (?, ?)")
            .await?;
        let ins_cached = conn
            .prepare("INSERT INTO typed (id, t) VALUES (?, ?)")
            .await?;
        assert_eq!(ins.effective_sql(), ins_cached.effective_sql());
        let affected = conn
            .execute_prepared_refs(&ins, &[ValueRef::I64(3), ValueRef::Str("c")])
            .await?;
        assert_eq!(affected, 1);

        let mut empty_qr = conn
            .query_refs("SELECT id FROM typed WHERE id = 999", &[])
            .await?;
        assert!(format!("{empty_qr:?}").contains("SqliteQueryResult"));
        assert!(empty_qr.current_row().is_none());
        assert!(empty_qr.next().await?.is_none());
        drop(empty_qr);

        let sel_stmt = conn
            .prepare("SELECT id, f, b, t, raw, dyn FROM typed WHERE id = ?")
            .await?;
        let mut empty_cached = conn
            .query_prepared_refs(&sel_stmt, &[ValueRef::I64(999)])
            .await?;
        assert_eq!(empty_cached.schema().len(), 6);
        assert!(empty_cached.next().await?.is_none());
        drop(empty_cached);

        let mut cached_qr = conn
            .query_refs(
                "SELECT id, f, b, t, raw, dyn FROM typed WHERE id = ?",
                &[ValueRef::I64(1)],
            )
            .await?;
        let row = cached_qr.next().await?.expect("expected row");
        assert_eq!(row.schema().len(), 6);
        assert_eq!(row.len(), 6);
        assert_eq!(row.get_ref(0)?, ValueRef::I64(1));
        assert!(matches!(row.get_ref(1)?, ValueRef::F64(v) if (v - 1.5).abs() < f64::EPSILON));
        assert!(matches!(
            row.get_ref(2)?,
            ValueRef::Bool(true) | ValueRef::I8(1)
        ));
        assert_eq!(row.get_ref(3)?, ValueRef::Str("a"));
        assert_eq!(row.get_ref(4)?, ValueRef::Bytes(&[1u8, 2]));
        assert_eq!(row.get_ref(5)?, ValueRef::I64(5_000_000_000));
        assert!(row.get_ref(99).is_err());
        drop(cached_qr);

        let uncached_empty = Statement::new("SELECT 1e100, NULL", ResultSchema::empty());
        let mut qr = conn.query_prepared_refs(&uncached_empty, &[]).await?;
        let row = qr.next().await?.expect("expected row");
        assert!(matches!(row.get_ref(0)?, ValueRef::F64(_)));
        assert_eq!(row.get_ref(1)?, ValueRef::Null);
        drop(qr);

        let uncached_non_empty = Statement::new(
            "SELECT id, t FROM typed ORDER BY id",
            ResultSchema::from_names(["id", "t"]),
        );
        let mut qr = conn.query_prepared_refs(&uncached_non_empty, &[]).await?;
        let mut rows_seen = 0usize;
        while let Some(row) = qr.next().await? {
            let _ = row.get_ref(0)?;
            let _ = row.get_ref(1)?;
            rows_seen += 1;
        }
        assert_eq!(rows_seen, 3);
        drop(qr);

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_sqlite_driver_errors_dialect_params_and_close() -> Result<()> {
        use super::*;
        use sqlparser::parser::Parser;

        let driver = Driver;
        assert!(TypedDriver::connect(&driver, "not a url").await.is_err());
        assert!(
            TypedDriver::connect(
                &driver,
                "sqlite:///nonexistent_rsql_dir_xyz/test.db?mode=ro"
            )
            .await
            .is_err()
        );

        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;

        let err_sql = "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 5) SELECT CASE WHEN x = 3 THEN json('bad') ELSE x END FROM cnt";
        let mut err_qr = conn.query_refs(err_sql, &[]).await?;
        while let Ok(row) = err_qr.next().await {
            assert!(row.is_some(), "expected stream error before EOF");
        }
        drop(err_qr);

        assert!(conn.execute_batch("INVALID SQL").await.is_err());
        assert!(conn.prepare("INVALID SQL").await.is_err());
        assert!(conn.query_refs("SELECT json('bad')", &[]).await.is_err());
        assert!(conn.execute_refs("INVALID SQL", &[]).await.is_err());

        let dialect = conn.dialect();
        for (sql, expected) in [
            ("SELECT 1", StatementMetadata::Query),
            ("INSERT INTO t (id) VALUES (4)", StatementMetadata::DML),
            ("CREATE TABLE t2 (id INT)", StatementMetadata::DDL),
            (
                "CREATE VIRTUAL TABLE vt USING fts5(content)",
                StatementMetadata::DDL,
            ),
            ("ATTACH DATABASE ':memory:' AS aux", StatementMetadata::DDL),
            ("PRAGMA table_list", StatementMetadata::Query),
            ("PRAGMA foreign_keys = 1", StatementMetadata::Unknown),
        ] {
            let stmts = Parser::parse_sql(dialect.as_ref(), sql).unwrap_or_default();
            let stmt = stmts.first().expect("expected stmt");
            assert_eq!(conn.match_statement(stmt), expected, "sql: {sql}");
        }

        let bytes = [1u8, 2];
        let arr = [Value::I32(1)];
        let _args = bind_sqlite_params(&[
            ValueRef::Null,
            ValueRef::Bool(true),
            ValueRef::I8(-1),
            ValueRef::I16(-2),
            ValueRef::I32(-3),
            ValueRef::I64(-4),
            ValueRef::I128(-5),
            ValueRef::U8(1),
            ValueRef::U16(2),
            ValueRef::U32(3),
            ValueRef::U64(4),
            ValueRef::U128(5),
            ValueRef::F32(1.5),
            ValueRef::F64(2.5),
            ValueRef::Str("hi"),
            ValueRef::Bytes(&bytes),
            ValueRef::Array(&arr),
        ])?;

        conn.close().await?;
        conn.close().await?;
        assert!(!conn.is_healthy().await);
        assert!(conn.execute_refs("SELECT 1", &[]).await.is_err());
        assert!(conn.query_refs("SELECT 1", &[]).await.is_err());
        assert!(conn.prepare("SELECT 1").await.is_err());
        assert!(conn.execute_batch("SELECT 1").await.is_err());
        Ok(())
    }

    #[test]
    fn test_map_sqlx_error_variants() {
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

        let mut sample = MockDbError {
            message: "msg".to_string(),
            code: None,
        };
        assert_eq!(format!("{sample}"), "msg");
        assert_eq!(sample.kind(), ErrorKind::Other);
        assert_eq!(sample.as_error().to_string(), "msg");
        assert_eq!(sample.as_error_mut().to_string(), "msg");
        assert_eq!(Box::new(sample).into_error().to_string(), "msg");

        let busy = sqlx::Error::Database(Box::new(MockDbError {
            message: "database is locked".to_string(),
            code: Some("5".to_string()),
        }));
        assert!(super::map_sqlx_error(busy).is_retryable());

        let locked = sqlx::Error::Database(Box::new(MockDbError {
            message: "table is locked".to_string(),
            code: Some("6".to_string()),
        }));
        assert!(super::map_sqlx_error(locked).is_retryable());

        let syntax = sqlx::Error::Database(Box::new(MockDbError {
            message: "syntax error".to_string(),
            code: Some("1".to_string()),
        }));
        assert!(!super::map_sqlx_error(syntax).is_retryable());

        let io = sqlx::Error::Io(std::io::Error::other("io"));
        assert!(matches!(
            super::map_sqlx_error(io).kind(),
            RsqlErrorKind::Connection(_)
        ));

        let proto = sqlx::Error::Protocol("proto".to_string());
        assert!(matches!(
            super::map_sqlx_error(proto).kind(),
            RsqlErrorKind::Connection(_)
        ));

        let other = sqlx::Error::RowNotFound;
        assert!(matches!(
            super::map_sqlx_error(other).kind(),
            RsqlErrorKind::IoError(_)
        ));
    }

    #[tokio::test]
    async fn test_dynamic_affinity_mismatch_ddl_cache_and_u64_overflow() -> Result<()> {
        use super::*;
        use rsql_driver::RowExt;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let _ = conn
            .execute_batch(
                "CREATE TABLE dyn_t (id INTEGER, txt TEXT, raw BLOB);
                 INSERT INTO dyn_t VALUES ('not_an_int', X'0102', X'CAFE');
                 INSERT INTO dyn_t VALUES (3.75, 'ok', X'BEEF');",
            )
            .await?;

        let mut qr = conn
            .query_refs("SELECT id, txt, raw FROM dyn_t", &[])
            .await?;
        let row1 = qr.next().await?.expect("row 1");
        // Mismatched runtime types in declared INTEGER/TEXT columns must error rather than coerce
        assert!(matches!(
            row1.get_i64(0).map_err(Error::into_kind),
            Err(RsqlErrorKind::Decode(_))
        ));
        assert!(matches!(
            row1.get_i32(0).map_err(Error::into_kind),
            Err(RsqlErrorKind::Decode(_))
        ));
        assert!(matches!(
            row1.get_str(1).map_err(Error::into_kind),
            Err(RsqlErrorKind::Decode(_))
        ));
        // Reading the blob column after mismatches works without borrowed_blob poisoning
        assert_eq!(row1.get::<&[u8]>(2)?, &[0xCA, 0xFE]);

        let row2 = qr.next().await?.expect("row 2");
        assert!(matches!(
            row2.get_i64(0).map_err(Error::into_kind),
            Err(RsqlErrorKind::Decode(_))
        ));
        assert_eq!(row2.get::<&str>(1)?, "ok");
        assert_eq!(row2.get::<&[u8]>(2)?, &[0xBE, 0xEF]);
        drop(qr);

        // Prepare caches schema; ALTER TABLE via execute_refs must invalidate cached schema
        let _prepared = conn.prepare("SELECT * FROM dyn_t").await?;
        let _ = conn
            .execute_refs("ALTER TABLE dyn_t ADD COLUMN extra TEXT DEFAULT 'z'", &[])
            .await?;
        let mut qr2 = conn.query_refs("SELECT * FROM dyn_t", &[]).await?;
        assert_eq!(qr2.schema().len(), 4);
        let r = qr2.next().await?.expect("row after alter");
        assert_eq!(r.get::<&str>(3)?, "z");
        drop(qr2);

        // Multi-statement DDL starting with BEGIN must also invalidate cached schema
        let _prepared2 = conn.prepare("SELECT * FROM dyn_t").await?;
        let _ = conn
            .execute_refs(
                "BEGIN; ALTER TABLE dyn_t ADD COLUMN multi_col TEXT DEFAULT 'm'; COMMIT;",
                &[],
            )
            .await?;
        let mut qr3 = conn.query_refs("SELECT * FROM dyn_t", &[]).await?;
        assert_eq!(qr3.schema().len(), 5);
        assert_eq!(
            qr3.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "txt", "raw", "extra", "multi_col"]
        );
        let r3 = qr3.next().await?.expect("row after multi-statement alter");
        assert_eq!(r3.get::<&str>(4)?, "m");
        drop(qr3);

        // Multi-statement DROP + CREATE on empty table must invalidate cached schema
        let _ = conn
            .execute_refs("CREATE TABLE empty_ddl_t (a INT)", &[])
            .await?;
        let prep_before = conn.prepare("SELECT * FROM empty_ddl_t").await?;
        assert_eq!(prep_before.schema().len(), 1);
        let _ = conn
            .execute_refs(
                "BEGIN; DROP TABLE empty_ddl_t; CREATE TABLE empty_ddl_t (a INT, b TEXT); COMMIT;",
                &[],
            )
            .await?;
        let prep_after = conn.prepare("SELECT * FROM empty_ddl_t").await?;
        assert_eq!(
            prep_after.schema().column_names().collect::<Vec<_>>(),
            vec!["a", "b"]
        );

        // u64::MAX parameter must return Conversion error instead of wrapping to -1
        assert!(matches!(
            conn.query_refs("SELECT ?", &[ValueRef::U64(u64::MAX)])
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::ConversionError(_))
        ));

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_native_transaction_savepoint_drop_rollback_and_pool_hygiene() -> Result<()> {
        use rsql_driver::{
            Pool, PoolConfig, TransactionExt, TypedConnection, TypedConnectionExt, TypedDriver,
            TypedTransaction, TypedTransactionExt,
        };

        let pool = Pool::new(
            Driver,
            DATABASE_URL,
            PoolConfig {
                max_connections: 1,
                ..Default::default()
            },
        );

        let mut conn = pool.get().await?;
        let _ = conn
            .execute(
                "CREATE TABLE tx_items (id INTEGER PRIMARY KEY, name TEXT)",
                (),
            )
            .await?;

        // Commit via zero-boxing TypedTransaction
        let mut tx = conn.begin_transaction().await?;
        let stmt = tx
            .prepare("INSERT INTO tx_items (id, name) VALUES (?, ?)")
            .await?;
        // Second prepare hits statement_cache
        let _stmt_cached = tx
            .prepare("INSERT INTO tx_items (id, name) VALUES (?, ?)")
            .await?;
        assert_eq!(tx.execute_prepared(&stmt, (1i64, "committed")).await?, 1);

        // Prepared SELECT (cached), DDL invalidation inside tx, and external uncached Statements
        exercise_sqlite_tx_ddl_and_external_statements(&mut tx).await?;

        // Savepoint rollback inside transaction
        tx.savepoint("sp1").await?;
        let _ = tx
            .execute(
                "INSERT INTO tx_items (id, name) VALUES (?, ?)",
                (2i64, "sp"),
            )
            .await?;
        tx.rollback_to_savepoint("sp1").await?;
        tx.release_savepoint("sp1").await?;

        let count: (i64,) = tx.query_one_as("SELECT COUNT(*) FROM tx_items", ()).await?;
        assert_eq!(count, (1,));
        tx.commit().await?;
        assert!(!conn.is_dirty());

        // Explicit mark_dirty + reset
        conn.mark_dirty();
        assert!(conn.is_dirty());
        conn.reset().await?;
        assert!(!conn.is_dirty());

        // Explicit rollback via dyn Transaction
        let mut dtx = conn.begin().await?;
        let _ = dtx
            .execute(
                "INSERT INTO tx_items (id, name) VALUES (?, ?)",
                (3i64, "rolled_back"),
            )
            .await?;
        dtx.rollback().await?;
        assert!(!conn.is_dirty());

        // Drop uncommitted transaction without commit/rollback, then return to pool
        let mut dropped_tx = conn.begin_transaction().await?;
        let _ = dropped_tx
            .execute(
                "INSERT INTO tx_items (id, name) VALUES (?, ?)",
                (4i64, "uncommitted"),
            )
            .await?;
        drop(dropped_tx);
        assert!(conn.is_dirty());
        drop(conn);

        // Next checkout from the pool must observe rolled-back state on a clean connection
        let mut conn2 = pool.get().await?;
        assert!(!conn2.is_dirty());
        let rows: Vec<(i64, String)> = conn2
            .query_as("SELECT id, name FROM tx_items ORDER BY id", ())
            .await?;
        assert_eq!(rows, vec![(1, "committed".to_string())]);
        drop(conn2);
        pool.close_idle().await;

        let mut closed_conn = TypedDriver::connect(&Driver, DATABASE_URL).await?;
        assert!(!closed_conn.is_dirty());
        closed_conn.close().await?;
        assert!(closed_conn.is_dirty());
        assert!(closed_conn.reset().await.is_err());
        assert!(closed_conn.begin_transaction().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_closed_pooled_connection_is_evicted_not_reused() -> Result<()> {
        use rsql_driver::{Pool, PoolConfig, TypedConnection, TypedConnectionExt};

        let pool = Pool::new(
            Driver,
            DATABASE_URL,
            PoolConfig {
                max_connections: 1,
                test_before_acquire: false,
                ..Default::default()
            },
        );

        let mut conn = pool.get().await?;
        assert!(!conn.is_dirty());
        conn.close().await?;
        assert!(conn.is_dirty());
        drop(conn);

        let mut conn2 = pool.get().await?;
        assert!(!conn2.is_dirty());
        let one: (i64,) = conn2.query_one_as("SELECT 1", ()).await?;
        assert_eq!(one, (1,));
        drop(conn2);
        pool.close_idle().await;
        Ok(())
    }

    async fn exercise_sqlite_tx_ddl_and_external_statements(
        tx: &mut super::SqliteTransaction<'_>,
    ) -> Result<()> {
        use rsql_driver::{ResultSchema, Row, Statement, TypedTransaction, TypedTransactionExt};

        let sel_stmt = tx.prepare("SELECT name FROM tx_items WHERE id = ?").await?;
        let mut pqr = tx.query_prepared(&sel_stmt, (1i64,)).await?;
        let prow = pqr.next().await?.expect("expected row");
        assert_eq!(prow.get_str(0)?, Some("committed"));
        drop(pqr);
        let mut cqr = tx
            .query("SELECT name FROM tx_items WHERE id = ?", (1i64,))
            .await?;
        let crow = cqr.next().await?.expect("expected row");
        assert_eq!(crow.get_str(0)?, Some("committed"));
        drop(cqr);
        assert!(
            tx.prepare("SELECT * FROM no_such_sqlite_tx_tbl")
                .await
                .is_err()
        );
        assert!(tx.execute("INVALID SQL SYNTAX", ()).await.is_err());
        let _ = tx
            .execute("CREATE TEMP TABLE tx_ddl_tmp (x INTEGER)", ())
            .await?;
        let _ = tx.execute("DROP TABLE tx_ddl_tmp", ()).await?;
        let ext_schema = Statement::new(
            "SELECT name FROM tx_items WHERE id = ?",
            ResultSchema::from_names(["name"]),
        );
        let mut ext_qr = tx.query_prepared(&ext_schema, (999i64,)).await?;
        assert!(ext_qr.next().await?.is_none());
        drop(ext_qr);
        let ext_empty = Statement::new(
            "SELECT id FROM tx_items WHERE id = ?",
            ResultSchema::empty(),
        );
        let mut ext_qr2 = tx.query_prepared(&ext_empty, (1i64,)).await?;
        let erow = ext_qr2.next().await?.expect("expected row");
        assert_eq!(erow.get_i64(0)?, Some(1));
        drop(ext_qr2);
        Ok(())
    }

    #[tokio::test]
    async fn test_rollback_and_query_ddl_cache_invalidation() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let _ = conn
            .execute_batch(
                "CREATE TABLE rb_t (a INTEGER);
                 INSERT INTO rb_t VALUES (1);
                 CREATE TABLE rb_empty (a INTEGER);",
            )
            .await?;

        // 1. Transactional ALTER TABLE + prepare + ROLLBACK invalidates cached 2-col schema.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn
            .execute_refs("ALTER TABLE rb_t ADD COLUMN extra TEXT DEFAULT 'tmp'", &[])
            .await?;
        let _ = conn
            .execute_refs("ALTER TABLE rb_empty ADD COLUMN extra TEXT", &[])
            .await?;
        assert_eq!(conn.prepare("SELECT * FROM rb_t").await?.schema().len(), 2);
        assert_eq!(
            conn.prepare("SELECT * FROM rb_empty").await?.schema().len(),
            2
        );
        let _ = conn.execute_refs("ROLLBACK", &[]).await?;

        // Schema captured BEFORE next() must match the rolled-back 1-column table.
        let mut qr = conn.query_refs("SELECT * FROM rb_t", &[]).await?;
        assert_eq!(qr.schema().column_names().collect::<Vec<_>>(), vec!["a"]);
        let row = qr.next().await?.expect("row after rollback");
        assert_eq!(row.to_owned_values()?, vec![Value::I64(1)]);
        drop(qr);

        // Empty table must not retain the rolled-back 2-column schema either, and should
        // expose the post-rollback 1-column schema via prepared metadata.
        let mut empty_qr = conn.query_refs("SELECT * FROM rb_empty", &[]).await?;
        assert_eq!(
            empty_qr.schema().column_names().collect::<Vec<_>>(),
            vec!["a"]
        );
        assert!(empty_qr.next().await?.is_none());
        drop(empty_qr);
        assert_eq!(
            conn.prepare("SELECT * FROM rb_empty").await?.schema().len(),
            1
        );

        // 2. ROLLBACK TO SAVEPOINT also invalidates cached schema.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn.execute_refs("SAVEPOINT sp1", &[]).await?;
        let _ = conn
            .execute_refs("ALTER TABLE rb_t ADD COLUMN sp_col TEXT", &[])
            .await?;
        assert_eq!(conn.prepare("SELECT * FROM rb_t").await?.schema().len(), 2);
        let _ = conn.execute_refs("ROLLBACK TO SAVEPOINT sp1", &[]).await?;
        let after_sp = conn.query_refs("SELECT * FROM rb_t", &[]).await?;
        assert_eq!(after_sp.schema().len(), 1);
        drop(after_sp);
        let _ = conn.execute_refs("COMMIT", &[]).await?;

        // 3. ALTER TABLE executed via query_refs invalidates cached schema.
        assert_eq!(conn.prepare("SELECT * FROM rb_t").await?.schema().len(), 1);
        let mut ddl_qr = conn
            .query_refs("ALTER TABLE rb_t ADD COLUMN b TEXT DEFAULT 'added'", &[])
            .await?;
        assert!(ddl_qr.next().await?.is_none());
        drop(ddl_qr);

        let mut after_ddl_q = conn.query_refs("SELECT * FROM rb_t", &[]).await?;
        assert_eq!(
            after_ddl_q.schema().column_names().collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        let r = after_ddl_q.next().await?.expect("row after query ddl");
        assert_eq!(
            r.to_owned_values()?,
            vec![Value::I64(1), Value::String("added".to_string())]
        );
        drop(after_ddl_q);

        // 4. Prepared DDL executed via query_prepared_refs invalidates and is not cached.
        let alter_stmt = conn
            .prepare("ALTER TABLE rb_empty ADD COLUMN c TEXT")
            .await?;
        assert_eq!(
            conn.prepare("SELECT * FROM rb_empty").await?.schema().len(),
            1
        );
        let mut prep_ddl_qr = conn.query_prepared_refs(&alter_stmt, &[]).await?;
        assert!(prep_ddl_qr.next().await?.is_none());
        drop(prep_ddl_qr);
        assert!(conn.statement_cache.is_empty());
        assert_eq!(
            conn.prepare("SELECT * FROM rb_empty").await?.schema().len(),
            2
        );

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_dyn_transaction_rollback_invalidates_cached_schema() -> Result<()> {
        use super::*;
        use rsql_driver::TransactionExt;

        let driver = Driver;
        let mut dyn_conn = rsql_driver::Driver::connect(&driver, DATABASE_URL).await?;
        let _ = dyn_conn.execute("CREATE TABLE tx_t (id INT)", ()).await?;
        let _ = dyn_conn.execute("INSERT INTO tx_t VALUES (42)", ()).await?;
        let mut tx = dyn_conn.begin().await?;
        let _ = tx
            .execute("ALTER TABLE tx_t ADD COLUMN extra TEXT", ())
            .await?;
        let tx_qr = tx.query("SELECT * FROM tx_t", ()).await?;
        assert_eq!(tx_qr.schema().len(), 2);
        drop(tx_qr);
        tx.rollback().await?;
        let mut post_tx = dyn_conn.query("SELECT * FROM tx_t", ()).await?;
        assert_eq!(post_tx.schema().len(), 1);
        assert_eq!(
            post_tx.next().await?.expect("row").to_owned_values()?,
            vec![Value::I64(42)]
        );
        drop(post_tx);
        dyn_conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_sqlite_dialect_lexing_cache_invalidation() -> Result<()> {
        use super::*;
        use rsql_driver::RowExt;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let _ = conn
            .execute_batch(
                "CREATE TABLE dialect_t ([a'b] INTEGER);
                 INSERT INTO dialect_t VALUES (1);",
            )
            .await?;

        // 1. Non-nested `/* /* */` closes at the first `*/` in SQLite and executes ALTER TABLE.
        assert_eq!(
            conn.prepare("SELECT * FROM dialect_t")
                .await?
                .schema()
                .len(),
            1
        );
        let _ = conn
            .execute_refs(
                "SELECT 1 /* /* */; ALTER TABLE dialect_t ADD COLUMN c2 TEXT DEFAULT 'b'; -- */",
                &[],
            )
            .await?;
        let mut qr1 = conn.query_refs("SELECT * FROM dialect_t", &[]).await?;
        assert_eq!(qr1.schema().len(), 2);
        let r1 = qr1.next().await?.expect("row after block-comment alter");
        assert_eq!(r1.get::<&str>(1)?, "b");
        drop(qr1);

        // 2. SQLite `[a'b]` delimited identifier containing an apostrophe must not swallow DDL.
        assert_eq!(
            conn.prepare("SELECT * FROM dialect_t")
                .await?
                .schema()
                .len(),
            2
        );
        let _ = conn
            .execute_refs(
                "SELECT [a'b] FROM dialect_t; ALTER TABLE dialect_t ADD COLUMN c3 TEXT DEFAULT 'c'; -- '",
                &[],
            )
            .await?;
        let mut qr2 = conn.query_refs("SELECT * FROM dialect_t", &[]).await?;
        assert_eq!(qr2.schema().len(), 3);
        let r2 = qr2.next().await?.expect("row after bracket-ident alter");
        assert_eq!(r2.get::<&str>(2)?, "c");
        drop(qr2);

        // 3. SQLite identifier `a$x$` containing `$x$` must not be treated as a PostgreSQL
        // dollar-quote and swallow trailing DDL.
        assert_eq!(
            conn.prepare("SELECT * FROM dialect_t")
                .await?
                .schema()
                .len(),
            3
        );
        let _ = conn
            .execute_refs(
                "SELECT 1 AS a$x$; ALTER TABLE dialect_t ADD COLUMN c4 TEXT DEFAULT 'd'; -- $x$",
                &[],
            )
            .await?;
        let mut qr3 = conn.query_refs("SELECT * FROM dialect_t", &[]).await?;
        assert_eq!(qr3.schema().len(), 4);
        let r3 = qr3.next().await?.expect("row after dollar-ident alter");
        assert_eq!(r3.get::<&str>(3)?, "d");
        drop(qr3);

        // 4. SQLite `a$x$` paired with `'foo$x$'` must not desync single quotes and hide DDL.
        assert_eq!(
            conn.prepare("SELECT * FROM dialect_t")
                .await?
                .schema()
                .len(),
            4
        );
        let _ = conn
            .execute_refs(
                "SELECT 1 AS a$x$, 'foo$x$'; ALTER TABLE dialect_t ADD COLUMN c5 TEXT DEFAULT 'e'; -- '",
                &[],
            )
            .await?;
        let mut qr4 = conn.query_refs("SELECT * FROM dialect_t", &[]).await?;
        assert_eq!(qr4.schema().len(), 5);
        let r4 = qr4
            .next()
            .await?
            .expect("row after dollar-quote desync alter");
        assert_eq!(r4.get::<&str>(4)?, "e");
        drop(qr4);

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_decoder_cache_populated_on_query_miss_and_cross_connection_prepared() -> Result<()>
    {
        use super::*;
        use rsql_driver::{RowExt, TypedConnectionExt};

        let driver = Driver;
        let mut conn1 = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let mut conn2 = TypedDriver::connect(&driver, DATABASE_URL).await?;

        let _ = conn1
            .execute_batch("CREATE TABLE cache_t (id INTEGER, name TEXT); INSERT INTO cache_t VALUES (1, 'a'), (2, 'b');")
            .await?;
        let _ = conn2
            .execute_batch("CREATE TABLE cache_t (id INTEGER, name TEXT); INSERT INTO cache_t VALUES (1, 'a'), (2, 'b');")
            .await?;

        // 1. Direct query_refs miss populates per-connection decoder cache.
        let sql = "SELECT id, name FROM cache_t WHERE id = ?";
        assert!(conn1.statement_cache.get(sql).is_none());
        let mut qr = conn1.query(sql, (1i64,)).await?;
        let row = qr.next().await?.expect("row 1");
        assert_eq!(row.get::<i64>(0)?, 1);
        assert_eq!(row.get::<&str>(1)?, "a");
        drop(qr);
        let cached = conn1.statement_cache.get(sql).expect("cache populated");
        assert_eq!(cached.declared.len(), 2);

        // Second execution hits cache (skips row-0 prefetch) and returns exact rows.
        let mut qr2 = conn1.query(sql, (2i64,)).await?;
        let row2 = qr2.next().await?.expect("row 2");
        assert_eq!(row2.get::<i64>(0)?, 2);
        assert_eq!(row2.get::<&str>(1)?, "b");
        drop(qr2);

        // 2. Statement prepared on conn1 populates conn2's cache on first execution.
        let stmt = conn1
            .prepare("SELECT name FROM cache_t WHERE id = ?")
            .await?;
        assert!(conn2.statement_cache.get(stmt.effective_sql()).is_none());
        let mut c2_qr = conn2.query_prepared(&stmt, (1i64,)).await?;
        assert_eq!(c2_qr.next().await?.expect("c2 row").get::<&str>(0)?, "a");
        drop(c2_qr);
        let c2_cached = conn2
            .statement_cache
            .get(stmt.effective_sql())
            .expect("conn2 cache populated on miss");
        assert_eq!(c2_cached.declared.len(), 1);

        // 3. Zero-row miss populates non-empty schema/decoders from prepared metadata;
        //    DDL via query invalidates cache.
        let empty_sql = "SELECT id FROM cache_t WHERE id = 999";
        let mut empty_qr = conn1.query(empty_sql, ()).await?;
        assert_eq!(
            empty_qr.schema().column_names().collect::<Vec<_>>(),
            vec!["id"]
        );
        assert!(empty_qr.next().await?.is_none());
        drop(empty_qr);
        let empty_cached = conn1
            .statement_cache
            .get(empty_sql)
            .expect("zero-row SELECT populates prepared column cache");
        assert_eq!(empty_cached.declared.len(), 1);

        let mut ddl_qr = conn1
            .query("CREATE TABLE qddl_tbl (id INTEGER)", ())
            .await?;
        assert!(ddl_qr.next().await?.is_none());
        drop(ddl_qr);
        assert!(conn1.statement_cache.get(sql).is_none());

        conn1.close().await?;
        assert!(conn1.query("SELECT 1", ()).await.is_err());
        conn2.close().await?;
        Ok(())
    }

    #[test]
    fn test_finished_transaction_rejects_reuse() {
        let mut dirty = false;
        let mut tx_desync = false;
        let mut cache = super::StatementCache::new(1);
        let mut tx = super::SqliteTransaction {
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

    #[tokio::test]
    async fn test_explain_invalidates_connection_and_transaction_caches() -> Result<()> {
        use super::*;
        let mut conn = TypedDriver::connect(&Driver, DATABASE_URL).await?;
        let select = "SELECT 1";
        let explain = "EXPLAIN SELECT 1";
        let _ = conn.prepare(select).await?;
        let _ = conn.execute_refs(select, &[]).await?;
        let _ = conn.prepare(explain).await?;
        assert!(conn.statement_cache.is_empty());

        let mut tx = conn.begin_transaction().await?;
        let _ = tx.prepare(select).await?;
        let statement = tx.prepare(explain).await?;
        assert!(tx.statement_cache.is_empty());
        let _ = tx.prepare(select).await?;
        let mut rows = tx.query_refs(explain, &[]).await?;
        assert!(rows.next().await?.is_some());
        drop(rows);
        assert!(tx.statement_cache.is_empty());
        let _ = tx.prepare(select).await?;
        let mut rows = tx.query_prepared_refs(&statement, &[]).await?;
        assert!(rows.next().await?.is_some());
        drop(rows);
        assert!(tx.statement_cache.is_empty());
        tx.rollback().await
    }

    #[tokio::test]
    async fn test_reset_rolls_back_manual_begin_and_evicts_tx_desync() -> Result<()> {
        use rsql_driver::{RowExt, TypedConnection, TypedConnectionExt, TypedTransaction};

        let mut conn = super::Connection::new("sqlite://").await?;
        conn.execute("CREATE TABLE reset_t (id INTEGER PRIMARY KEY)", ())
            .await?;

        // Manual BEGIN + INSERT + mark_dirty() -> reset() must roll back the open transaction
        conn.execute("BEGIN", ()).await?;
        conn.execute("INSERT INTO reset_t VALUES (1)", ()).await?;
        conn.mark_dirty();
        assert!(conn.is_dirty());
        conn.reset().await?;
        assert!(!conn.is_dirty());

        let mut qr = conn.query("SELECT COUNT(*) FROM reset_t", ()).await?;
        let count: i64 = qr.next().await?.expect("count row").get(0)?;
        assert_eq!(count, 0);
        drop(qr);

        // Reset when no transaction is active succeeds cleanly
        conn.mark_dirty();
        conn.reset().await?;
        assert!(!conn.is_dirty());

        // Dropped transaction rolls back cleanly on reset()
        let mut tx = conn.begin_transaction().await?;
        tx.execute_refs("INSERT INTO reset_t VALUES (2)", &[])
            .await?;
        drop(tx);
        assert!(conn.is_dirty());
        conn.reset().await?;
        assert!(!conn.is_dirty());

        let mut qr = conn.query("SELECT COUNT(*) FROM reset_t", ()).await?;
        let count: i64 = qr.next().await?.expect("count row").get(0)?;
        assert_eq!(count, 0);
        drop(qr);

        // Desynchronized transaction state causes reset() to fail so the pool evicts it
        conn.tx_desync = true;
        assert!(conn.is_dirty());
        assert!(conn.reset().await.is_err());

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_sqlite_rejects_unknown_params_and_isolates_named_memory_dbs() -> Result<()> {
        use rsql_driver::{RowExt, TypedConnection, TypedConnectionExt};

        // Unknown / SQL-injection query parameters must be rejected
        for bad in [
            "sqlite://?x=1;ATTACH+DATABASE+'/tmp/pwn.db'+AS+pwn",
            "sqlite://?writable_schema=ON",
            "sqlite://?journal_mode=WAL;SELECT+1",
            "sqlite://?busy_timeout=not_a_number",
            "sqlite://?busy_timeout=2147483648",
            "sqlite://?vfs=",
            "sqlite:///tmp/bad%00.db",
            "sqlite:////attacker/share/evil.db",
        ] {
            assert!(
                super::Connection::new(bad).await.is_err(),
                "expected invalid URL: {bad}"
            );
        }
        // mode=memory&mode=ro must clear force_in_memory (last-wins) and fail on missing file.
        assert!(
            super::Connection::new(
                "sqlite:///definitely_nonexistent_rsql_test_xyz.db?mode=memory&mode=ro"
            )
            .await
            .is_err()
        );

        // Safe allowlisted pragmas work
        let mut safe_conn =
            super::Connection::new("sqlite://?foreign_keys=on&busy_timeout=1000").await?;
        let mut qr = safe_conn.query("PRAGMA foreign_keys", ()).await?;
        assert_eq!(qr.next().await?.expect("row").get::<i64>(0)?, 1);
        drop(qr);
        safe_conn.close().await?;

        // Named shared-cache in-memory databases must not collide across distinct names
        let mut db1_a =
            super::Connection::new("sqlite:///named_mem_db1?mode=memory&cache=shared").await?;
        let mut db1_b =
            super::Connection::new("sqlite:///named_mem_db1?mode=memory&cache=shared").await?;
        let mut db2 =
            super::Connection::new("sqlite:///named_mem_db2?mode=memory&cache=shared").await?;

        db1_a
            .execute("CREATE TABLE only_in_db1 (id INT)", ())
            .await?;
        db1_a
            .execute("INSERT INTO only_in_db1 VALUES (42)", ())
            .await?;

        let mut qr_b = db1_b.query("SELECT id FROM only_in_db1", ()).await?;
        assert_eq!(qr_b.next().await?.expect("shared row").get::<i64>(0)?, 42);
        drop(qr_b);

        assert!(db2.query("SELECT id FROM only_in_db1", ()).await.is_err());

        db1_a.close().await?;
        db1_b.close().await?;
        db2.close().await?;
        Ok(())
    }
}
