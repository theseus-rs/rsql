use crate::metadata;
use crate::results::{MySqlColKind, MySqlQueryResult, build_schema_and_decoders};
use futures_util::TryStreamExt;
use rsql_driver::{
    BoxFuture, DynConnectionRef, DynTransaction, Error, Metadata, Result, ResultSchema, Statement,
    StatementCache, Transaction, TypedConnection, TypedDriver, TypedTransaction, ValueRef,
    may_invalidate_schema, validate_savepoint_name,
};
use sqlparser::dialect::{Dialect, MySqlDialect};
use sqlx::mysql::{MySqlArguments, MySqlConnectOptions};
use sqlx::{
    Arguments, AssertSqlSafe, Connection as SqlxConnection, Executor, MySqlConnection,
    Row as SqlxRow, SqlSafeStr, SqlStr,
};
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

#[derive(Debug)]
pub struct Connection {
    url: String,
    inner: Option<MySqlConnection>,
    statement_cache: StatementCache<String, CachedMySqlStatement>,
    dirty: bool,
}

/// Driver-native `MySQL` transaction wrapping `sqlx::Transaction<'c, sqlx::MySql>`.
///
/// Dropping a [`MySqlTransaction`] without calling [`commit`](TypedTransaction::commit) or
/// [`rollback`](TypedTransaction::rollback) queues an automatic rollback on the underlying
/// `sqlx::MySqlConnection` and synchronously marks the parent [`Connection`] dirty so
/// [`PooledConnection`](rsql_driver::PooledConnection) completes cleanup or evicts it on return.
#[derive(Debug)]
pub struct MySqlTransaction<'c> {
    tx: Option<sqlx::Transaction<'c, sqlx::MySql>>,
    statement_cache: &'c mut StatementCache<String, CachedMySqlStatement>,
    dirty: &'c mut bool,
    finished: bool,
}

impl Drop for MySqlTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            *self.dirty = true;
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

    fn take_tx(&mut self) -> Result<sqlx::Transaction<'c, sqlx::MySql>> {
        self.tx
            .take()
            .ok_or_else(|| Error::connection("MySQL transaction is already finished"))
    }

    async fn exec_raw(&mut self, sql: &str) -> Result<u64> {
        let conn = self.conn_mut()?;
        let res = sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(conn)
            .await
            .map_err(|error| map_sqlx_error(&error))?;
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
        if invalidates {
            conn.clear_cached_statements()
                .await
                .map_err(|error| map_sqlx_error(&error))?;
            if params.is_empty() {
                let res = sqlx::raw_sql(AssertSqlSafe(sql))
                    .execute(conn)
                    .await
                    .map_err(|error| map_sqlx_error(&error))?;
                return Ok(res.rows_affected());
            }
        }
        let rows = sqlx::query_with(sql_str, args)
            .persistent(!invalidates)
            .execute(conn)
            .await
            .map_err(|error| map_sqlx_error(&error))?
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
            .map_err(|error| map_sqlx_error(&error))?;
        let (schema, decoders) = build_schema_and_decoders(desc.columns(), Some(&desc.nullable));

        if invalidates {
            conn.clear_cached_statements()
                .await
                .map_err(|error| map_sqlx_error(&error))?;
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
            .map_err(|error| map_sqlx_error(&error))?;
        let _ = self
            .exec_raw(&format!("ROLLBACK TO SAVEPOINT {name}"))
            .await?;
        Ok(())
    }

    async fn commit(mut self) -> Result<()> {
        self.finished = true;
        self.statement_cache.clear();
        if let Some(conn) = self.tx.as_deref_mut()
            && conn.clear_cached_statements().await.is_err()
        {
            *self.dirty = true;
        }
        let tx = self.take_tx()?;
        if let Err(error) = tx.commit().await {
            *self.dirty = true;
            return Err(map_sqlx_error(&error));
        }
        Ok(())
    }

    async fn rollback(mut self) -> Result<()> {
        self.finished = true;
        self.statement_cache.clear();
        if let Some(conn) = self.tx.as_deref_mut()
            && conn.clear_cached_statements().await.is_err()
        {
            *self.dirty = true;
        }
        let tx = self.take_tx()?;
        if let Err(error) = tx.rollback().await {
            *self.dirty = true;
            return Err(map_sqlx_error(&error));
        }
        Ok(())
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
    let args = bind_mysql_params(params)?;
    if !persistent {
        conn.clear_cached_statements()
            .await
            .map_err(|error| map_sqlx_error(&error))?;
    }
    let mut stream = sqlx::query_with(sql.clone(), args)
        .persistent(persistent)
        .fetch(conn);
    if persistent
        && cached.as_ref().is_some_and(|c| !c.1.is_empty())
        && let Some((schema, decoders)) = cached
    {
        return Ok(MySqlQueryResult::new(schema, decoders, None, Some(stream)));
    }
    let first_row = stream
        .try_next()
        .await
        .map_err(|error| map_sqlx_error(&error))?;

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
        let (schema, decoders) = cached.unwrap_or_else(|| (ResultSchema::empty(), Arc::from([])));
        Ok(MySqlQueryResult::new(schema, decoders, None, None))
    }
}

impl Connection {
    /// Creates a new connection to the `MySQL` database.
    ///
    /// # Errors
    /// Returns an error if the connection to the database fails.
    pub async fn new(url: &str, _password: Option<String>) -> Result<Self> {
        let options = MySqlConnectOptions::from_str(url)
            .map_err(|error| Error::connection(error.to_string()))?;
        let connection = MySqlConnection::connect_with(&options)
            .await
            .map_err(|error| Error::connection(error.to_string()))?;

        Ok(Self {
            url: url.to_string(),
            inner: Some(connection),
            statement_cache: StatementCache::default(),
            dirty: false,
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
        let tx = conn.begin().await.map_err(|error| map_sqlx_error(&error))?;
        Ok(MySqlTransaction {
            tx: Some(tx),
            statement_cache: &mut self.statement_cache,
            dirty: &mut self.dirty,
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
        if invalidates {
            conn.clear_cached_statements()
                .await
                .map_err(|error| map_sqlx_error(&error))?;
            if params.is_empty() {
                let res = sqlx::raw_sql(AssertSqlSafe(sql))
                    .execute(conn)
                    .await
                    .map_err(|error| map_sqlx_error(&error))?;
                return Ok(res.rows_affected());
            }
        }
        let rows = sqlx::query_with(sql_str, args)
            .persistent(!invalidates)
            .execute(conn)
            .await
            .map_err(|error| map_sqlx_error(&error))?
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
            .map_err(|error| map_sqlx_error(&error))?;
        let (schema, decoders) = build_schema_and_decoders(desc.columns(), Some(&desc.nullable));

        if invalidates {
            conn.clear_cached_statements()
                .await
                .map_err(|error| map_sqlx_error(&error))?;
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
            .map_err(|error| map_sqlx_error(&error))?;
        let res = sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(conn)
            .await
            .map_err(|error| map_sqlx_error(&error))?;
        Ok(res.rows_affected())
    }

    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        Box::pin(async move {
            let tx = self.begin_transaction().await?;
            Ok(Box::new(DynTransaction::new(tx)) as Box<dyn Transaction + 'c>)
        })
    }

    fn is_dirty(&self) -> bool {
        self.dirty
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    async fn reset(&mut self) -> Result<()> {
        self.statement_cache.clear();
        let conn = self.conn_mut()?;
        conn.clear_cached_statements()
            .await
            .map_err(|error| map_sqlx_error(&error))?;
        conn.ping().await.map_err(|error| map_sqlx_error(&error))?;
        self.dirty = false;
        Ok(())
    }

    async fn close(&mut self) -> Result<()> {
        if let Some(conn) = self.inner.take() {
            conn.close()
                .await
                .map_err(|error| Error::io(error.to_string()))?;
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

pub(crate) fn map_sqlx_error(error: &sqlx::Error) -> Error {
    match error {
        sqlx::Error::Database(db_err) => {
            let sqlstate = db_err.code().map(std::borrow::Cow::into_owned);
            let retryable = matches!(sqlstate.as_deref(), Some("40001" | "HY000"));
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
                let d = chrono::NaiveDate::from_ymd_opt(
                    i32::from(v.year()),
                    u32::from(v.month().unsigned_abs()),
                    u32::from(v.day().unsigned_abs()),
                )
                .unwrap_or_default();
                args.add(d)
            }
            ValueRef::Time(v) => {
                let t = chrono::NaiveTime::from_hms_nano_opt(
                    u32::from(v.hour().unsigned_abs()),
                    u32::from(v.minute().unsigned_abs()),
                    u32::from(v.second().unsigned_abs()),
                    v.subsec_nanosecond().unsigned_abs(),
                )
                .unwrap_or_default();
                args.add(t)
            }
            ValueRef::DateTime(v) => {
                let d = chrono::NaiveDate::from_ymd_opt(
                    i32::from(v.year()),
                    u32::from(v.month().unsigned_abs()),
                    u32::from(v.day().unsigned_abs()),
                )
                .unwrap_or_default();
                let t = chrono::NaiveTime::from_hms_nano_opt(
                    u32::from(v.hour().unsigned_abs()),
                    u32::from(v.minute().unsigned_abs()),
                    u32::from(v.second().unsigned_abs()),
                    v.subsec_nanosecond().unsigned_abs(),
                )
                .unwrap_or_default();
                args.add(chrono::NaiveDateTime::new(d, t))
            }
            ValueRef::Timestamp(ts) => {
                let nanos = u32::try_from(ts.subsec_nanosecond()).map_err(|error| {
                    Error::conversion(format!("invalid timestamp nanos: {error}"))
                })?;
                let utc = chrono::DateTime::<chrono::Utc>::from_timestamp(ts.as_second(), nanos)
                    .ok_or_else(|| {
                        Error::conversion(format!("timestamp out of chrono range: {ts}"))
                    })?;
                args.add(utc)
            }
            ValueRef::Map(_) | ValueRef::Array(_) => {
                let json = serde_json::to_string(value).map_err(|error| {
                    Error::conversion(format!("invalid JSON parameter: {error}"))
                })?;
                args.add(json)
            }
            other => args.add(other.to_string()),
        };
        bind_res.map_err(|error| Error::io(error.to_string()))?;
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
            url: "mysql://user:pass@localhost:3306/testdb".to_string(),
            inner: None,
            statement_cache: StatementCache::default(),
            dirty: false,
        }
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
        let mapped = map_sqlx_error(&retryable_40001);
        assert!(mapped.is_retryable());
        assert_eq!(mapped.sqlstate(), Some("40001"));
        assert_eq!(mapped.to_string(), "deadlock");

        let retryable_hy000 = sqlx::Error::Database(Box::new(MockDbError {
            message: "lock wait timeout".to_string(),
            code: Some("HY000".to_string()),
        }));
        assert!(map_sqlx_error(&retryable_hy000).is_retryable());

        let non_retryable = sqlx::Error::Database(Box::new(MockDbError {
            message: "table not found".to_string(),
            code: Some("42S02".to_string()),
        }));
        let mapped = map_sqlx_error(&non_retryable);
        assert!(!mapped.is_retryable());
        assert_eq!(mapped.sqlstate(), Some("42S02"));

        let no_code = sqlx::Error::Database(Box::new(MockDbError {
            message: "unknown".to_string(),
            code: None,
        }));
        let mapped = map_sqlx_error(&no_code);
        assert!(!mapped.is_retryable());
        assert_eq!(mapped.sqlstate(), None);

        let io_err = sqlx::Error::Io(std::io::Error::other("broken pipe"));
        assert!(matches!(
            map_sqlx_error(&io_err).kind(),
            RsqlErrorKind::Connection(_)
        ));

        let proto_err = sqlx::Error::Protocol("bad packet".to_string());
        assert!(matches!(
            map_sqlx_error(&proto_err).kind(),
            RsqlErrorKind::Connection(_)
        ));

        let tls_err = sqlx::Error::Tls(Box::new(std::io::Error::other("tls failure")));
        assert!(matches!(
            map_sqlx_error(&tls_err).kind(),
            RsqlErrorKind::Connection(_)
        ));

        let other_err = sqlx::Error::RowNotFound;
        assert!(matches!(
            map_sqlx_error(&other_err).kind(),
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
            ValueRef::Timestamp(
                jiff::tz::Offset::UTC
                    .to_timestamp(jiff::civil::datetime(2024, 6, 15, 12, 34, 56, 789_000_000))
                    .map_err(|e| Error::conversion(e.to_string()))?,
            ),
            ValueRef::Uuid(sqlx::types::Uuid::nil()),
            ValueRef::Array(&array_items),
            json_map.as_ref(),
        ];
        let _args = bind_mysql_params(&params)?;
        Ok(())
    }

    #[tokio::test]
    async fn test_closed_connection_and_cache_paths() -> Result<()> {
        let mut conn = closed_connection();
        assert_eq!(conn.url(), "mysql://user:pass@localhost:3306/testdb");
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
        assert!(!conn.is_dirty());
        conn.mark_dirty();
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
}
