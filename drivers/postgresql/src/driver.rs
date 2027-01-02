use crate::metadata;
use crate::results::{PgColKind, PostgreSqlQueryResult, build_schema_and_decoders};
use futures_util::TryStreamExt;
use postgresql_embedded::{PostgreSQL, Settings, Status, VersionReq};
use rsql_driver::{
    BoxFuture, DynConnectionRef, DynTransaction, Error, Metadata, Result, ResultSchema, Statement,
    StatementCache, StatementMetadata, Transaction, TypedConnection, TypedDriver, TypedTransaction,
    Value, ValueRef, convert_to_numbered_placeholders, default_match_statement,
    may_invalidate_schema, temporal,
};
use sqlparser::ast::Statement as SqlStatement;
use sqlparser::dialect::{Dialect, PostgreSqlDialect};
use sqlx::postgres::types::Oid;
use sqlx::postgres::{PgArgumentBuffer, PgArguments, PgConnectOptions, PgTypeInfo};
use sqlx::{
    Arguments, AssertSqlSafe, Connection as SqlxConnection, Encode, Executor, PgConnection,
    Postgres, Row as SqlxRow, SqlSafeStr, SqlStr, Type as SqlxType,
};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use tracing::debug;
use url::Url;

const POSTGRESQL_EMBEDDED_VERSION: &str = "=18.6.1";

#[derive(Clone, Debug)]
struct CachedPgStatement {
    sql: SqlStr,
    schema: Arc<ResultSchema>,
    decoders: Arc<[PgColKind]>,
    has_extras: bool,
}

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "postgresql"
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
    postgresql: Option<PostgreSQL>,
    inner: Option<PgConnection>,
    statement_cache: StatementCache<String, CachedPgStatement>,
    dirty: bool,
}

/// Driver-native `PostgreSQL` transaction wrapping `sqlx::Transaction<'c, sqlx::Postgres>`.
///
/// Dropping a [`PostgreSqlTransaction`] without calling [`commit`](TypedTransaction::commit) or
/// [`rollback`](TypedTransaction::rollback) queues an automatic rollback on the underlying
/// `sqlx::PgConnection` and synchronously marks the parent [`Connection`] dirty so
/// [`PooledConnection`](rsql_driver::PooledConnection) completes cleanup or evicts it on return.
#[derive(Debug)]
pub struct PostgreSqlTransaction<'c> {
    tx: Option<sqlx::Transaction<'c, Postgres>>,
    statement_cache: &'c mut StatementCache<String, CachedPgStatement>,
    dirty: &'c mut bool,
    finished: bool,
}

impl Drop for PostgreSqlTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            *self.dirty = true;
            self.statement_cache.clear();
        }
    }
}

impl<'c> PostgreSqlTransaction<'c> {
    fn conn_mut(&mut self) -> Result<&mut PgConnection> {
        self.tx
            .as_deref_mut()
            .ok_or_else(|| Error::connection("PostgreSQL transaction is already finished"))
    }

    fn conn_and_cache(
        &mut self,
    ) -> Result<(
        &mut PgConnection,
        &mut StatementCache<String, CachedPgStatement>,
    )> {
        let conn = self
            .tx
            .as_deref_mut()
            .ok_or_else(|| Error::connection("PostgreSQL transaction is already finished"))?;
        Ok((conn, self.statement_cache))
    }

    fn take_tx(&mut self) -> Result<sqlx::Transaction<'c, Postgres>> {
        self.tx
            .take()
            .ok_or_else(|| Error::connection("PostgreSQL transaction is already finished"))
    }
}

impl TypedTransaction for PostgreSqlTransaction<'_> {
    type QueryResult<'t>
        = PostgreSqlQueryResult<'t>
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
        let rewritten = convert_to_numbered_placeholders(sql);
        let (sql_str, invalidates) =
            if let Some(cached) = self.statement_cache.get(rewritten.as_ref()) {
                (cached.sql.clone(), false)
            } else {
                let invalidates = may_invalidate_schema(rewritten.as_ref());
                if invalidates {
                    self.statement_cache.clear();
                }
                (
                    AssertSqlSafe(rewritten.as_ref()).into_sql_str(),
                    invalidates,
                )
            };
        let args = bind_pg_params(params)?;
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
        let rewritten = convert_to_numbered_placeholders(sql);
        let cached = self.statement_cache.get(rewritten.as_ref()).cloned();
        let (sql_str, meta, persistent) = if let Some(entry) = cached {
            (
                entry.sql,
                Some((entry.schema, entry.decoders, entry.has_extras)),
                true,
            )
        } else {
            let invalidates = may_invalidate_schema(rewritten.as_ref());
            if invalidates {
                self.statement_cache.clear();
            }
            (
                AssertSqlSafe(rewritten.as_ref()).into_sql_str(),
                None,
                !invalidates,
            )
        };
        let (conn, cache) = self.conn_and_cache()?;
        query_on_conn(
            conn,
            cache,
            Some(rewritten.as_ref()),
            sql_str,
            params,
            meta,
            persistent,
        )
        .await
    }

    async fn prepare<'t, 'p>(&'t mut self, sql: &'p str) -> Result<Statement>
    where
        't: 'p,
    {
        let rewritten = convert_to_numbered_placeholders(sql);
        if let Some(cached) = self.statement_cache.get(rewritten.as_ref()) {
            return Ok(Statement::with_rewritten_sql(
                sql,
                rewritten.as_ref(),
                Arc::clone(&cached.schema),
            ));
        }

        let invalidates = may_invalidate_schema(rewritten.as_ref());
        if invalidates {
            self.statement_cache.clear();
        }
        let sql_str = AssertSqlSafe(rewritten.as_ref()).into_sql_str();
        let conn = self.conn_mut()?;
        let desc = conn
            .describe(sql_str.clone())
            .await
            .map_err(map_sqlx_error)?;
        let (schema, decoders, has_extras) =
            build_schema_and_decoders(desc.columns(), Some(&desc.nullable));

        if invalidates {
            conn.clear_cached_statements()
                .await
                .map_err(map_sqlx_error)?;
        } else {
            self.statement_cache.insert(
                rewritten.as_ref().to_string(),
                CachedPgStatement {
                    sql: sql_str,
                    schema: Arc::clone(&schema),
                    decoders,
                    has_extras,
                },
            );
        }

        Ok(Statement::with_rewritten_sql(
            sql,
            rewritten.as_ref(),
            schema,
        ))
    }

    async fn execute_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        't: 'p,
    {
        let effective = stmt.effective_sql();
        let (sql_str, invalidates) = if let Some(cached) = self.statement_cache.get(effective) {
            (cached.sql.clone(), false)
        } else {
            let invalidates = may_invalidate_schema(effective);
            if invalidates {
                self.statement_cache.clear();
            }
            (AssertSqlSafe(effective).into_sql_str(), invalidates)
        };
        let args = bind_pg_params(params)?;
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
            (
                entry.sql,
                Some((entry.schema, entry.decoders, entry.has_extras)),
                true,
            )
        } else {
            let invalidates = may_invalidate_schema(effective);
            if invalidates {
                self.statement_cache.clear();
            }
            let meta = if invalidates || stmt.schema().is_empty() {
                None
            } else {
                Some((Arc::clone(stmt.schema()), Arc::from([]), false))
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
        self.finished = true;
        self.statement_cache.clear();
        let mut tx = self.take_tx()?;
        *self.dirty |= tx.clear_cached_statements().await.is_err();
        let result = tx.commit().await;
        *self.dirty |= result.is_err();
        result.map_err(map_sqlx_error)
    }

    async fn rollback(mut self) -> Result<()> {
        self.finished = true;
        self.statement_cache.clear();
        let mut tx = self.take_tx()?;
        *self.dirty |= tx.clear_cached_statements().await.is_err();
        let result = tx.rollback().await;
        *self.dirty |= result.is_err();
        result.map_err(map_sqlx_error)
    }
}

async fn query_on_conn<'c>(
    conn: &'c mut PgConnection,
    cache: &mut StatementCache<String, CachedPgStatement>,
    cache_key: Option<&str>,
    sql: SqlStr,
    params: &[ValueRef<'_>],
    cached: Option<(Arc<ResultSchema>, Arc<[PgColKind]>, bool)>,
    persistent: bool,
) -> Result<PostgreSqlQueryResult<'c>> {
    let args = bind_pg_params(params)?;
    if !persistent {
        conn.clear_cached_statements()
            .await
            .map_err(map_sqlx_error)?;
    }
    let mut stream = sqlx::query_with(sql.clone(), args)
        .persistent(persistent)
        .fetch(conn);
    if persistent
        && cached.as_ref().is_some_and(|c| !c.1.is_empty())
        && let Some((schema, decoders, has_extras)) = cached
    {
        return Ok(PostgreSqlQueryResult::new(
            schema,
            decoders,
            has_extras,
            None,
            Some(stream),
        ));
    }
    let first_row = stream.try_next().await.map_err(map_sqlx_error)?;

    if let Some(row) = first_row {
        let (schema, decoders, has_extras) = build_schema_and_decoders(row.columns(), None);
        if persistent
            && !decoders.is_empty()
            && let Some(key) = cache_key
        {
            cache.insert(
                key.to_string(),
                CachedPgStatement {
                    sql,
                    schema: Arc::clone(&schema),
                    decoders: Arc::clone(&decoders),
                    has_extras,
                },
            );
        }
        Ok(PostgreSqlQueryResult::new(
            schema,
            decoders,
            has_extras,
            Some(row),
            Some(stream),
        ))
    } else {
        let (schema, decoders, has_extras) =
            cached.unwrap_or_else(|| (ResultSchema::empty(), Arc::from([]), false));
        Ok(PostgreSqlQueryResult::new(
            schema, decoders, has_extras, None, None,
        ))
    }
}

fn embedded_settings(
    url: &str,
    parameters: &HashMap<String, String>,
    password: Option<String>,
) -> Result<Settings> {
    let mut settings = Settings::from_url(url).map_err(Error::io_from)?;
    if !parameters.contains_key("version") {
        settings.version =
            VersionReq::from_str(POSTGRESQL_EMBEDDED_VERSION).map_err(Error::io_from)?;
    }
    if let Some(password) = password {
        settings.password = password;
    }
    Ok(settings)
}

impl Connection {
    /// Creates a new connection to the `PostgreSQL` database.
    ///
    /// # Errors
    /// Returns an error if the connection to the database fails.
    pub async fn new(url: &str, password: Option<String>) -> Result<Self> {
        let parsed_url = Url::parse(url)?;
        let query_parameters: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();
        let embedded = query_parameters
            .get("embedded")
            .is_some_and(|value| value == "true");
        let mut database_url = url.to_string();

        let postgresql = if embedded {
            let settings = embedded_settings(url, &query_parameters, password)?;
            let mut postgresql = PostgreSQL::new(settings);
            postgresql.setup().await.map_err(Error::io_from)?;
            let version = postgresql.settings().version.clone();
            debug!("Starting embedded PostgreSQL {version} server");
            postgresql.start().await.map_err(Error::io_from)?;

            let database_name = "embedded";
            postgresql
                .create_database(database_name)
                .await
                .map_err(Error::io_from)?;
            let settings = postgresql.settings();
            database_url = settings.url(database_name);
            Some(postgresql)
        } else {
            None
        };

        let options =
            PgConnectOptions::from_str(database_url.as_str()).map_err(Error::connection_from)?;
        let connection = PgConnection::connect_with(&options)
            .await
            .map_err(Error::connection_from)?;

        Ok(Self {
            url: url.to_string(),
            postgresql,
            inner: Some(connection),
            statement_cache: StatementCache::default(),
            dirty: false,
        })
    }

    /// Starts a zero-boxing driver-native [`PostgreSqlTransaction`] backed by `sqlx::Transaction`.
    ///
    /// # Errors
    /// Returns an error if the connection is closed or starting the transaction fails.
    pub async fn begin_transaction(&mut self) -> Result<PostgreSqlTransaction<'_>> {
        let conn = self
            .inner
            .as_mut()
            .ok_or_else(|| Error::connection("PostgreSQL connection is closed"))?;
        let tx = conn.begin().await.map_err(map_sqlx_error)?;
        Ok(PostgreSqlTransaction {
            tx: Some(tx),
            statement_cache: &mut self.statement_cache,
            dirty: &mut self.dirty,
            finished: false,
        })
    }

    fn conn_mut(&mut self) -> Result<&mut PgConnection> {
        self.inner
            .as_mut()
            .ok_or_else(|| Error::connection("PostgreSQL connection is closed"))
    }

    /// Executes `sql` and returns a streaming [`PostgreSqlQueryResult`].
    ///
    /// When `cached` provides pre-resolved column metadata from `prepare`, the stream is returned
    /// immediately without awaiting the first row; any runtime SQL error on the first row surfaces
    /// on the first `QueryResult::poll_advance` / `next()` call rather than from `query*()`.
    async fn query_internal<'c>(
        &'c mut self,
        cache_key: Option<&str>,
        sql: SqlStr,
        params: &[ValueRef<'_>],
        cached: Option<(Arc<ResultSchema>, Arc<[PgColKind]>, bool)>,
        persistent: bool,
    ) -> Result<PostgreSqlQueryResult<'c>> {
        let conn = self
            .inner
            .as_mut()
            .ok_or_else(|| Error::connection("PostgreSQL connection is closed"))?;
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
    type QueryResult<'c> = PostgreSqlQueryResult<'c>;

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
        let rewritten = convert_to_numbered_placeholders(sql);
        let (sql_str, invalidates) =
            if let Some(cached) = self.statement_cache.get(rewritten.as_ref()) {
                (cached.sql.clone(), false)
            } else {
                let invalidates = may_invalidate_schema(rewritten.as_ref());
                if invalidates {
                    self.statement_cache.clear();
                }
                (
                    AssertSqlSafe(rewritten.as_ref()).into_sql_str(),
                    invalidates,
                )
            };
        let args = bind_pg_params(params)?;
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
        let rewritten = convert_to_numbered_placeholders(sql);
        let cached = self.statement_cache.get(rewritten.as_ref()).cloned();
        let (sql_str, meta, persistent) = if let Some(entry) = cached {
            (
                entry.sql,
                Some((entry.schema, entry.decoders, entry.has_extras)),
                true,
            )
        } else {
            let invalidates = may_invalidate_schema(rewritten.as_ref());
            if invalidates {
                self.statement_cache.clear();
            }
            (
                AssertSqlSafe(rewritten.as_ref()).into_sql_str(),
                None,
                !invalidates,
            )
        };
        self.query_internal(Some(rewritten.as_ref()), sql_str, params, meta, persistent)
            .await
    }

    async fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> Result<Statement>
    where
        'c: 'p,
    {
        let rewritten = convert_to_numbered_placeholders(sql);
        if let Some(cached) = self.statement_cache.get(rewritten.as_ref()) {
            return Ok(Statement::with_rewritten_sql(
                sql,
                rewritten.as_ref(),
                Arc::clone(&cached.schema),
            ));
        }

        let invalidates = may_invalidate_schema(rewritten.as_ref());
        if invalidates {
            self.statement_cache.clear();
        }
        let sql_str = AssertSqlSafe(rewritten.as_ref()).into_sql_str();
        let conn = self.conn_mut()?;
        let desc = conn
            .describe(sql_str.clone())
            .await
            .map_err(map_sqlx_error)?;
        let (schema, decoders, has_extras) =
            build_schema_and_decoders(desc.columns(), Some(&desc.nullable));

        if invalidates {
            // `PgConnection::describe` caches the prepared statement inside `sqlx`; clear it so
            // invalidating statements never persist in the driver statement cache.
            conn.clear_cached_statements()
                .await
                .map_err(map_sqlx_error)?;
        } else {
            self.statement_cache.insert(
                rewritten.as_ref().to_string(),
                CachedPgStatement {
                    sql: sql_str,
                    schema: Arc::clone(&schema),
                    decoders,
                    has_extras,
                },
            );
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
        let effective = stmt.effective_sql();
        let (sql_str, invalidates) = if let Some(cached) = self.statement_cache.get(effective) {
            (cached.sql.clone(), false)
        } else {
            let invalidates = may_invalidate_schema(effective);
            if invalidates {
                self.statement_cache.clear();
            }
            (AssertSqlSafe(effective).into_sql_str(), invalidates)
        };
        let args = bind_pg_params(params)?;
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
            (
                entry.sql,
                Some((entry.schema, entry.decoders, entry.has_extras)),
                true,
            )
        } else {
            let invalidates = may_invalidate_schema(effective);
            if invalidates {
                self.statement_cache.clear();
            }
            let meta = if invalidates || stmt.schema().is_empty() {
                None
            } else {
                Some((Arc::clone(stmt.schema()), Arc::from([]), false))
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
            .map_err(map_sqlx_error)?;
        conn.ping().await.map_err(map_sqlx_error)?;
        self.dirty = false;
        Ok(())
    }

    async fn close(&mut self) -> Result<()> {
        if let Some(conn) = self.inner.take() {
            conn.close().await.map_err(Error::io_from)?;
        }

        if let Some(postgresql) = &self.postgresql
            && postgresql.status() == Status::Started
        {
            postgresql.stop().await.map_err(Error::io_from)?;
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
        Box::new(PostgreSqlDialect {})
    }

    fn match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        let default = default_match_statement(statement);
        match default {
            StatementMetadata::Unknown => match statement {
                SqlStatement::CreateExtension { .. } | SqlStatement::CreateFunction { .. } => {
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
            let sqlstate = db_err.code().map(std::borrow::Cow::into_owned);
            let retryable = matches!(sqlstate.as_deref(), Some("40001" | "40P01" | "55P03"));
            Error::query_with_state(db_err.message().to_string(), sqlstate, retryable)
        }
        sqlx::Error::Io(_) | sqlx::Error::Protocol(_) | sqlx::Error::Tls(_) => {
            Error::connection(error.to_string())
        }
        _ => Error::io(error.to_string()),
    }
}

/// Untyped PostgreSQL `NULL` parameter (OID 0) so PostgreSQL infers the parameter type from
/// column/expression context instead of assuming `TEXT`.
struct PgNull;

impl SqlxType<Postgres> for PgNull {
    fn type_info() -> PgTypeInfo {
        PgTypeInfo::with_oid(Oid(0))
    }

    fn compatible(_ty: &PgTypeInfo) -> bool {
        true
    }
}

impl Encode<'_, Postgres> for PgNull {
    fn encode_by_ref(
        &self,
        _buf: &mut PgArgumentBuffer,
    ) -> std::result::Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        Ok(sqlx::encode::IsNull::Yes)
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PgArrayElemKind {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    Text,
    Bytes,
    Decimal,
    Date,
    Time,
    DateTime,
    Timestamp,
    Uuid,
    Jsonb,
}

fn infer_pg_array_kind(items: &[Value]) -> Option<PgArrayElemKind> {
    let mut kind: Option<PgArrayElemKind> = None;
    for item in items {
        let item_kind = match item {
            Value::Null => continue,
            Value::Bool(_) => PgArrayElemKind::Bool,
            Value::I8(_) | Value::I16(_) | Value::U8(_) => PgArrayElemKind::Int2,
            Value::I32(_) | Value::U16(_) => PgArrayElemKind::Int4,
            Value::I64(_) | Value::U32(_) | Value::U64(_) => PgArrayElemKind::Int8,
            Value::F32(_) => PgArrayElemKind::Float4,
            Value::F64(_) => PgArrayElemKind::Float8,
            Value::Bytes(_) => PgArrayElemKind::Bytes,
            Value::Decimal(_) => PgArrayElemKind::Decimal,
            Value::Date(_) => PgArrayElemKind::Date,
            Value::Time(_) => PgArrayElemKind::Time,
            Value::DateTime(_) => PgArrayElemKind::DateTime,
            Value::Timestamp(_) => PgArrayElemKind::Timestamp,
            Value::Uuid(_) => PgArrayElemKind::Uuid,
            Value::Map(_) => PgArrayElemKind::Jsonb,
            _ => PgArrayElemKind::Text,
        };
        kind = Some(match (kind, item_kind) {
            (None, k) => k,
            (Some(a), b) if a == b => a,
            (Some(PgArrayElemKind::Int2), PgArrayElemKind::Int4)
            | (Some(PgArrayElemKind::Int4), PgArrayElemKind::Int2) => PgArrayElemKind::Int4,
            (Some(PgArrayElemKind::Int2 | PgArrayElemKind::Int4), PgArrayElemKind::Int8)
            | (Some(PgArrayElemKind::Int8), PgArrayElemKind::Int2 | PgArrayElemKind::Int4) => {
                PgArrayElemKind::Int8
            }
            (Some(PgArrayElemKind::Float4), PgArrayElemKind::Float8)
            | (Some(PgArrayElemKind::Float8), PgArrayElemKind::Float4) => PgArrayElemKind::Float8,
            _ => PgArrayElemKind::Text,
        });
    }
    kind
}

fn value_to_i16(v: &Value) -> Result<i16> {
    match v {
        Value::I8(n) => Ok(i16::from(*n)),
        Value::I16(n) => Ok(*n),
        Value::U8(n) => Ok(i16::from(*n)),
        other => Err(Error::conversion(format!(
            "cannot convert array element {other} to INT2"
        ))),
    }
}

fn value_to_i32(v: &Value) -> Result<i32> {
    match v {
        Value::I8(n) => Ok(i32::from(*n)),
        Value::I16(n) => Ok(i32::from(*n)),
        Value::I32(n) => Ok(*n),
        Value::U8(n) => Ok(i32::from(*n)),
        Value::U16(n) => Ok(i32::from(*n)),
        other => Err(Error::conversion(format!(
            "cannot convert array element {other} to INT4"
        ))),
    }
}

fn value_to_i64(v: &Value) -> Result<i64> {
    match v {
        Value::I8(n) => Ok(i64::from(*n)),
        Value::I16(n) => Ok(i64::from(*n)),
        Value::I32(n) => Ok(i64::from(*n)),
        Value::I64(n) => Ok(*n),
        Value::U8(n) => Ok(i64::from(*n)),
        Value::U16(n) => Ok(i64::from(*n)),
        Value::U32(n) => Ok(i64::from(*n)),
        Value::U64(n) => i64::try_from(*n).map_err(|error| {
            Error::conversion(format!(
                "u64 array element {n} exceeds PostgreSQL BIGINT range: {error}"
            ))
        }),
        other => Err(Error::conversion(format!(
            "cannot convert array element {other} to INT8"
        ))),
    }
}

fn bind_typed_pg_array<T>(
    args: &mut PgArguments,
    items: &[Value],
    convert: impl Fn(&Value) -> Result<T>,
) -> Result<()>
where
    Vec<Option<T>>: for<'q> Encode<'q, Postgres> + SqlxType<Postgres> + Send + 'static,
{
    let vals: Vec<Option<T>> = items
        .iter()
        .map(|v| match v {
            Value::Null => Ok(None),
            other => convert(other).map(Some),
        })
        .collect::<Result<_>>()?;
    args.add(vals).map_err(Error::io_from)
}

fn bind_pg_array(args: &mut PgArguments, items: &[Value]) -> Result<()> {
    bind_pg_array_as(args, items, infer_pg_array_kind(items))
}

fn bind_pg_array_as(
    args: &mut PgArguments,
    items: &[Value],
    kind: Option<PgArrayElemKind>,
) -> Result<()> {
    match kind {
        None => {
            let nulls: Vec<Option<String>> = items.iter().map(|_| None).collect();
            args.add(nulls).map_err(Error::io_from)
        }
        Some(PgArrayElemKind::Bool) => bind_typed_pg_array(args, items, |v| match v {
            Value::Bool(b) => Ok(*b),
            other => Err(Error::conversion(format!("expected bool, got {other}"))),
        }),
        Some(PgArrayElemKind::Int2) => bind_typed_pg_array(args, items, value_to_i16),
        Some(PgArrayElemKind::Int4) => bind_typed_pg_array(args, items, value_to_i32),
        Some(PgArrayElemKind::Int8) => bind_typed_pg_array(args, items, value_to_i64),
        Some(PgArrayElemKind::Float4) => bind_typed_pg_array(args, items, |v| match v {
            Value::F32(f) => Ok(*f),
            other => Err(Error::conversion(format!("expected f32, got {other}"))),
        }),
        Some(PgArrayElemKind::Float8) => bind_typed_pg_array(args, items, |v| match v {
            Value::F32(f) => Ok(f64::from(*f)),
            Value::F64(f) => Ok(*f),
            other => Err(Error::conversion(format!("expected f64, got {other}"))),
        }),
        Some(PgArrayElemKind::Bytes) => bind_typed_pg_array(args, items, |v| match v {
            Value::Bytes(b) => Ok(b.clone()),
            other => Err(Error::conversion(format!("expected bytes, got {other}"))),
        }),
        Some(PgArrayElemKind::Decimal) => bind_typed_pg_array(args, items, |v| match v {
            Value::Decimal(d) => Ok(*d),
            other => Err(Error::conversion(format!("expected decimal, got {other}"))),
        }),
        Some(PgArrayElemKind::Date) => bind_typed_pg_array(args, items, |v| match v {
            Value::Date(d) => temporal::date(*d),
            other => Err(Error::conversion(format!("expected date, got {other}"))),
        }),
        Some(PgArrayElemKind::Time) => bind_typed_pg_array(args, items, |v| match v {
            Value::Time(t) => temporal::time(*t),
            other => Err(Error::conversion(format!("expected time, got {other}"))),
        }),
        Some(PgArrayElemKind::DateTime) => bind_typed_pg_array(args, items, |v| match v {
            Value::DateTime(dt) => temporal::datetime(*dt),
            other => Err(Error::conversion(format!("expected datetime, got {other}"))),
        }),
        Some(PgArrayElemKind::Timestamp) => bind_typed_pg_array(args, items, |v| match v {
            Value::Timestamp(ts) => temporal::timestamp(*ts),
            other => Err(Error::conversion(format!(
                "expected timestamp, got {other}"
            ))),
        }),
        Some(PgArrayElemKind::Uuid) => bind_typed_pg_array(args, items, |v| match v {
            Value::Uuid(u) => Ok(*u),
            other => Err(Error::conversion(format!("expected uuid, got {other}"))),
        }),
        Some(PgArrayElemKind::Jsonb) => bind_typed_pg_array(args, items, |v| {
            serde_json::to_value(v)
                .map(sqlx::types::Json)
                .map_err(|error| Error::conversion(format!("invalid JSON element: {error}")))
        }),
        Some(PgArrayElemKind::Text) => bind_typed_pg_array(args, items, |v| match v {
            Value::String(s) => Ok(s.clone()),
            other => Ok(other.to_string()),
        }),
    }
}

fn json_parameter(json: String) -> Result<Box<sqlx::types::JsonRawValue>> {
    sqlx::types::JsonRawValue::from_string(json)
        .map_err(|error| Error::conversion(format!("invalid JSON parameter: {error}")))
}

fn bind_pg_params(params: &[ValueRef<'_>]) -> Result<PgArguments> {
    let mut args = PgArguments::default();
    for value in params {
        let bind_res = match value {
            ValueRef::Null => args.add(PgNull),
            ValueRef::Bool(v) => args.add(*v),
            ValueRef::I8(v) => args.add(i16::from(*v)),
            ValueRef::I16(v) => args.add(*v),
            ValueRef::I32(v) => args.add(*v),
            ValueRef::I64(v) => args.add(*v),
            ValueRef::U8(v) => args.add(i16::from(*v)),
            ValueRef::U16(v) => args.add(i32::from(*v)),
            ValueRef::U32(v) => args.add(i64::from(*v)),
            ValueRef::U64(v) => {
                let signed = i64::try_from(*v).map_err(|error| {
                    Error::conversion(format!(
                        "u64 parameter {v} exceeds PostgreSQL BIGINT range: {error}"
                    ))
                })?;
                args.add(signed)
            }
            ValueRef::F32(v) => args.add(*v),
            ValueRef::F64(v) => args.add(*v),
            ValueRef::Str(v) => args.add(*v),
            ValueRef::Json(v) => args.add(json_parameter((*v).to_string())?),
            ValueRef::Bytes(v) => args.add(*v),
            ValueRef::Decimal(v) => args.add(*v),
            ValueRef::Date(v) => args.add(temporal::date(*v)?),
            ValueRef::Time(v) => args.add(temporal::time(*v)?),
            ValueRef::DateTime(v) => args.add(temporal::datetime(*v)?),
            ValueRef::Timestamp(ts) => args.add(temporal::timestamp(*ts)?),
            ValueRef::Uuid(v) => args.add(*v),
            ValueRef::Array(items) => {
                bind_pg_array(&mut args, items)?;
                continue;
            }
            ValueRef::Map(_) => {
                let json_str = serde_json::to_string(value)
                    .map_err(|error| Error::conversion(format!("invalid JSON map: {error}")))?;
                args.add(json_parameter(json_str)?)
            }
            other => args.add(other.to_string()),
        };
        bind_res.map_err(Error::io_from)?;
    }
    Ok(args)
}

// postgresql_embedded does not publish a PostgreSQL asset for Windows ARM.
#[cfg(all(test, not(all(target_os = "windows", target_arch = "aarch64"))))]
mod test {
    use crate::Driver;
    use jiff::tz::Offset;
    use jiff::{Timestamp, civil};
    use rsql_driver::{
        ConnectionExt, Driver as _, ErrorKind as RsqlErrorKind, QueryResult, QueryResultExt,
        Result, Row, Value,
    };
    use serde_json::json;
    use std::str::FromStr;

    const DATABASE_URL: &str = "postgresql://?embedded=true";

    #[tokio::test]
    async fn test_driver_connect() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;
        assert_eq!(DATABASE_URL, connection.url());
        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_connection_interface() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute("CREATE TABLE person (id INTEGER, name VARCHAR(20))", ())
            .await?;

        let rows = connection
            .execute("INSERT INTO person (id, name) VALUES (1, 'foo')", ())
            .await?;
        assert_eq!(rows, 1);

        let mut query_result = connection.query("SELECT id, name FROM person", ()).await?;
        assert_eq!(
            query_result.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "name"]
        );
        let row = query_result.next().await?.expect("row");
        assert_eq!(
            row.to_owned_values()?,
            vec![Value::I32(1), Value::String("foo".to_string())]
        );
        assert!(query_result.next().await?.is_none());
        drop(query_result);

        let metadata = connection.metadata().await?;
        let catalog = metadata.current_catalog().expect("catalog");
        let schema = catalog.current_schema().expect("schema");
        assert!(schema.tables().any(|table| table.name() == "person"));

        connection.close().await?;
        Ok(())
    }

    #[expect(clippy::expect_used, reason = "test helper requires a result row")]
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
        let result = test_data_type("SELECT CAST('1' as bytea)").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::Bytes(vec![49]));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_string() -> Result<()> {
        let result = test_data_type("SELECT CAST('foo' as char(3))").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::String("foo".to_string()));

        let result = test_data_type("SELECT CAST('foo' as varchar(5))").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::String("foo".to_string()));

        let result = test_data_type("SELECT 'foo'::TEXT").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::String("foo".to_string()));

        let result = test_data_type("SELECT ARRAY['foo','bar']::TEXT[]").await?;
        assert_eq!(
            result,
            Some(Value::Array(vec![
                Value::String("foo".into()),
                Value::String("bar".into())
            ]))
        );

        let result = test_data_type("SELECT CAST(B'101' as bit(3))").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::String("101".to_string()));

        let result =
            test_data_type("SELECT ARRAY[CAST(B'10' as bit(2)), CAST(B'101' as bit(3))]").await?;
        assert_eq!(
            result,
            Some(Value::Array(vec![
                Value::String("10".into()),
                Value::String("101".into())
            ]))
        );

        let result = test_data_type("SELECT CAST(B'10101' as bit varying(5))").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::String("10101".to_string()));

        let result = test_data_type(
            "SELECT ARRAY[CAST(B'10' as bit varying(5)), CAST(B'101' as bit varying(5))]",
        )
        .await?;
        assert_eq!(
            result,
            Some(Value::Array(vec![
                Value::String("10".into()),
                Value::String("101".into())
            ]))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_i16() -> Result<()> {
        let result = test_data_type("SELECT 32767::INT2").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::I16(32_767));

        let result = test_data_type("SELECT ARRAY[0,32767]::INT2[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::I16(0)));
            assert_eq!(value.get(1), Some(&Value::I16(32_767)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_i32() -> Result<()> {
        let result = test_data_type("SELECT 2147483647::INT4").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::I32(2_147_483_647));

        let result = test_data_type("SELECT ARRAY[0,2147483647]::INT4[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::I32(0)));
            assert_eq!(value.get(1), Some(&Value::I32(2_147_483_647)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_i64() -> Result<()> {
        let result = test_data_type("SELECT 2147483647::INT8").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::I64(2_147_483_647));

        let result = test_data_type("SELECT ARRAY[0,2147483647]::INT8[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::I64(0)));
            assert_eq!(value.get(1), Some(&Value::I64(2_147_483_647)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_bool() -> Result<()> {
        let result = test_data_type("SELECT 1::BOOL").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::Bool(true));

        let result = test_data_type("SELECT ARRAY[0,1]::BOOL[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::Bool(false)));
            assert_eq!(value.get(1), Some(&Value::Bool(true)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_f32() -> Result<()> {
        let result = test_data_type("SELECT 1.234::FLOAT4").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::F32(1.234));

        let result = test_data_type("SELECT ARRAY[0,1.234]::FLOAT4[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::F32(0.0)));
            assert_eq!(value.get(1), Some(&Value::F32(1.234)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_f64() -> Result<()> {
        let result = test_data_type("SELECT 1.234::FLOAT8").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::F64(1.234));

        let result = test_data_type("SELECT ARRAY[0,1.234]::FLOAT8[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::F64(0.0)));
            assert_eq!(value.get(1), Some(&Value::F64(1.234)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_decimal() -> Result<()> {
        let result = test_data_type("SELECT 1.23::DECIMAL(10,2)").await?;
        let value = result.expect("value is None");
        assert_eq!(
            value,
            Value::Decimal(rust_decimal::Decimal::from_str("1.23").expect("invalid decimal"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_date() -> Result<()> {
        let result = test_data_type("SELECT CAST('1983-01-01' as date)").await?;
        let value = result.expect("value is None");
        let date = civil::date(1983, 1, 1);
        assert_eq!(value, Value::Date(date));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_time() -> Result<()> {
        let result = test_data_type("SELECT CAST('1:23:45' as time)").await?;
        let value = result.expect("value is None");
        let time = civil::time(1, 23, 45, 0);
        assert_eq!(value, Value::Time(time));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_date_time() -> Result<()> {
        let result = test_data_type("SELECT CAST('1983-01-01 1:23:45' as timestamp)").await?;
        let value = result.expect("value is None");
        let date_time = civil::datetime(1983, 1, 1, 1, 23, 45, 0);
        assert_eq!(value, Value::DateTime(date_time));

        let now = Offset::UTC.to_datetime(Timestamp::now());
        let result = test_data_type("SELECT now()").await?;
        let value = result.expect("value is None");
        if let Value::DateTime(value) = value {
            assert!(value > now);
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_json() -> Result<()> {
        let result = test_data_type(r#"SELECT CAST('{"key": "value"}' as json)"#).await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::from(json!({"key": "value"})));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_null() -> Result<()> {
        let result = test_data_type("SELECT pg_sleep(0)").await?;
        assert_eq!(result, Some(Value::Null));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_not_supported() -> Result<()> {
        let result = test_data_type("SELECT CAST('<a>b</a> as xml)").await;
        assert!(result.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_prepare_params_batch_and_streaming() -> Result<()> {
        use rsql_driver::{LimitQueryResult, RowExt};

        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;
        assert!(connection.is_healthy().await);

        let _ = connection
            .execute_batch(
                "CREATE TABLE items (id INTEGER, name TEXT, payload BYTEA, amount NUMERIC(10, 2));
                 INSERT INTO items VALUES (1, 'seed', '\\x0102'::bytea, 10.50);",
            )
            .await?;

        let blob = vec![3u8, 4, 5];
        let dec = rust_decimal::Decimal::from_str("42.75").expect("decimal");
        let inserted = connection
            .execute(
                "INSERT INTO items (id, name, payload, amount) VALUES (?, ?, ?, ?)",
                (2i32, "hello", &blob, dec),
            )
            .await?;
        assert_eq!(inserted, 1);

        let stmt = connection
            .prepare("SELECT id, name, payload, amount FROM items WHERE id = ?")
            .await?;
        assert_eq!(
            stmt.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "name", "payload", "amount"]
        );

        let mut res = connection.query_prepared(&stmt, (2i32,)).await?;
        let row = res.next().await?.expect("row");
        assert_eq!(row.get::<i32>(0)?, 2);
        assert_eq!(row.get::<&str>(1)?, "hello");
        assert_eq!(row.get::<&[u8]>(2)?, &[3u8, 4, 5]);
        assert_eq!(row.get::<rust_decimal::Decimal>(3)?, dec);
        assert!(res.next().await?.is_none());
        drop(res);

        // Stream 2000 rows + early drop via LimitQueryResult + verify connection remains usable
        let stream = connection
            .query(
                "SELECT g::INT4 AS id, 'v_' || g AS label FROM generate_series(1, 2000) g",
                (),
            )
            .await?;
        let mut limited = LimitQueryResult::new(stream, 50);
        let mut count = 0usize;
        while let Some(row) = limited.next().await? {
            assert!(row.get::<&str>(1)?.starts_with("v_"));
            count += 1;
        }
        assert_eq!(count, 50);
        assert!(limited.truncated());
        drop(limited);

        let mut check = connection.query("SELECT 99::INT4", ()).await?;
        assert_eq!(check.next().await?.expect("row").get::<i32>(0)?, 99);
        drop(check);

        connection.close().await?;
        Ok(())
    }

    #[test]
    fn test_map_sqlx_error_variants() {
        use super::*;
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

        for code in ["40001", "40P01", "55P03"] {
            let err = sqlx::Error::Database(Box::new(MockDbError {
                message: "transient".to_string(),
                code: Some(code.to_string()),
            }));
            let mapped = map_sqlx_error(err);
            assert!(mapped.is_retryable());
            assert_eq!(mapped.sqlstate(), Some(code));
        }
        let non_retryable = sqlx::Error::Database(Box::new(MockDbError {
            message: "syntax".to_string(),
            code: Some("42601".to_string()),
        }));
        assert!(!map_sqlx_error(non_retryable).is_retryable());

        assert!(matches!(
            map_sqlx_error(sqlx::Error::Io(std::io::Error::other("io"))).kind(),
            RsqlErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_sqlx_error(sqlx::Error::Protocol("proto".to_string())).kind(),
            RsqlErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_sqlx_error(sqlx::Error::Tls(Box::new(std::io::Error::other("tls")))).kind(),
            RsqlErrorKind::Connection(_)
        ));
        assert!(matches!(
            map_sqlx_error(sqlx::Error::RowNotFound).kind(),
            RsqlErrorKind::IoError(_)
        ));
    }

    #[test]
    fn test_driver_identifier_and_bind_pg_params() -> Result<()> {
        use super::*;
        use rsql_driver::Driver as DynDriverTrait;

        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "postgresql");
        assert_eq!(DynDriverTrait::identifier(&driver), "postgresql");
        assert_eq!(format!("{driver:?}"), "Driver");

        let bytes = [1u8, 2, 3];
        let arr = [Value::I32(1)];
        let json_map = Value::from(json!({"k": 1}));
        let _args = bind_pg_params(&[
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
            ValueRef::Date(civil::date(2024, 6, 15)),
            ValueRef::Time(civil::time(12, 34, 56, 789_000_000)),
            ValueRef::DateTime(civil::datetime(2024, 6, 15, 12, 34, 56, 789_000_000)),
            ValueRef::Uuid(uuid::Uuid::nil()),
            ValueRef::Array(&arr),
            json_map.as_ref(),
        ])?;
        assert!(matches!(
            bind_pg_params(&[ValueRef::U64(u64::MAX)]).map_err(Error::into_kind),
            Err(RsqlErrorKind::ConversionError(_))
        ));
        assert!(matches!(
            bind_pg_params(&[ValueRef::Json("{invalid")]).map_err(Error::into_kind),
            Err(RsqlErrorKind::ConversionError(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_closed_connection_connect_errors_and_match_statement() -> Result<()> {
        use super::*;
        use rsql_driver::Driver as DynDriverTrait;
        use sqlparser::parser::Parser;

        let driver = Driver;
        assert!(matches!(
            TypedDriver::connect(&driver, "not a url")
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            DynDriverTrait::connect(&driver, "not a url")
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new("http://localhost:5432/db", None)
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));
        assert!(matches!(
            Connection::new("postgresql://postgres@127.0.0.1:1/db", None)
                .await
                .map_err(Error::into_kind),
            Err(RsqlErrorKind::Connection(_))
        ));

        let mut conn = Connection {
            url: "postgresql://localhost/test".to_string(),
            postgresql: None,
            inner: None,
            statement_cache: StatementCache::default(),
            dirty: false,
        };
        assert_eq!(conn.url(), "postgresql://localhost/test");
        assert!(format!("{conn:?}").contains("Connection"));
        assert!(!conn.is_healthy().await);
        conn.close().await?;

        let dialect = conn.dialect();
        for (sql, expected) in [
            ("SELECT 1", StatementMetadata::Query),
            ("INSERT INTO t VALUES (1)", StatementMetadata::DML),
            ("CREATE TABLE t (id INT)", StatementMetadata::DDL),
            (
                "CREATE EXTENSION IF NOT EXISTS pgcrypto",
                StatementMetadata::DDL,
            ),
            (
                "CREATE FUNCTION f() RETURNS INT LANGUAGE SQL AS 'SELECT 1'",
                StatementMetadata::DDL,
            ),
            ("SHOW ALL", StatementMetadata::Unknown),
        ] {
            let stmts = Parser::parse_sql(dialect.as_ref(), sql).unwrap_or_default();
            let stmt = stmts.first().expect("expected stmt");
            assert_eq!(conn.match_statement(stmt), expected, "sql: {sql}");
        }

        assert!(conn.execute_refs("SELECT 1", &[]).await.is_err());
        assert!(conn.query_refs("SELECT 1", &[]).await.is_err());
        assert!(conn.prepare("SELECT 1").await.is_err());
        assert!(conn.execute_batch("SELECT 1").await.is_err());
        assert!(conn.metadata().await.is_err());

        let uncached_empty = Statement::new("SELECT 1", ResultSchema::empty());
        assert!(
            conn.execute_prepared_refs(&uncached_empty, &[])
                .await
                .is_err()
        );
        assert!(
            conn.query_prepared_refs(&uncached_empty, &[])
                .await
                .is_err()
        );

        let uncached_named = Statement::new("SELECT 2", ResultSchema::from_names(["a"]));
        assert!(
            conn.query_prepared_refs(&uncached_named, &[])
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_embedded_prepared_and_cache_paths() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;

        let _ = conn
            .execute_batch("CREATE TABLE pg_ext (id INT4 PRIMARY KEY, label TEXT);")
            .await?;

        let ins = conn
            .prepare("INSERT INTO pg_ext (id, label) VALUES (?, ?)")
            .await?;
        let ins2 = conn
            .prepare("INSERT INTO pg_ext (id, label) VALUES (?, ?)")
            .await?;
        assert_eq!(ins.effective_sql(), ins2.effective_sql());
        assert_eq!(
            conn.execute_prepared_refs(&ins, &[ValueRef::I32(1), ValueRef::Str("one")])
                .await?,
            1
        );

        let mut empty_qr = conn
            .query_refs("SELECT id FROM pg_ext WHERE id = 999", &[])
            .await?;
        assert!(format!("{empty_qr:?}").contains("PostgreSqlQueryResult"));
        assert!(empty_qr.current_row().is_none());
        assert!(empty_qr.next().await?.is_none());
        drop(empty_qr);

        let sel = conn
            .prepare("SELECT id, label FROM pg_ext WHERE id = ?")
            .await?;
        let mut empty_cached = conn
            .query_prepared_refs(&sel, &[ValueRef::I32(999)])
            .await?;
        assert_eq!(empty_cached.schema().len(), 2);
        assert!(empty_cached.next().await?.is_none());
        drop(empty_cached);

        let mut cached_qr = conn
            .query_refs(
                "SELECT id, label FROM pg_ext WHERE id = ?",
                &[ValueRef::I32(1)],
            )
            .await?;
        assert!(cached_qr.next().await?.is_some());
        drop(cached_qr);

        let uncached_stmt = Statement::new(
            "SELECT id, label FROM pg_ext ORDER BY id",
            ResultSchema::from_names(["id", "label"]),
        );
        let mut uqr = conn.query_prepared_refs(&uncached_stmt, &[]).await?;
        assert!(uqr.next().await?.is_some());
        drop(uqr);

        conn.close().await?;
        assert!(!conn.is_healthy().await);
        Ok(())
    }

    #[tokio::test]
    async fn test_embedded_extended_types_and_errors() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;

        let sql = r#"
            SELECT
                '67e5501c-a4aa-4262-8fb4-62e25b247b4f'::uuid,
                ARRAY['67e5501c-a4aa-4262-8fb4-62e25b247b4f'::uuid],
                42::oid,
                ARRAY[1::oid, 2::oid],
                'A'::"char",
                '{"a":1}'::jsonb,
                ARRAY['{"a":1}'::json],
                ARRAY['{"a":1}'::jsonb],
                ARRAY['\x0102'::bytea],
                ARRAY[1.25::numeric(10,2)],
                ARRAY['2024-01-01'::date],
                ARRAY['01:02:03'::time],
                ARRAY['2024-01-01 01:02:03'::timestamp],
                ARRAY[now()],
                NULL::"char",
                NULL::bit(2),
                NULL::json,
                NULL::int4[]
        "#;
        let mut qr = conn.query_refs(sql, &[]).await?;
        let row = qr.next().await?.expect("expected row");
        assert_eq!(row.schema().len(), 18);
        assert_eq!(row.len(), 18);
        for idx in 0..14 {
            assert!(!row.get_ref(idx)?.is_null(), "col {idx}");
        }
        for idx in 14..18 {
            assert_eq!(row.get_ref(idx)?, ValueRef::Null, "col {idx}");
        }
        assert!(row.get_ref(99).is_err());
        drop(qr);

        let mut extra_qr = conn
            .query_refs(
                "SELECT B'10'::bit(2), '{\"k\":1}'::json FROM generate_series(1, 2)",
                &[],
            )
            .await?;
        let mut count = 0usize;
        while let Some(row) = extra_qr.next().await? {
            assert_eq!(row.get_ref(0)?, ValueRef::Str("10"));
            assert!(!row.get_ref(1)?.is_null());
            count += 1;
        }
        assert_eq!(count, 2);
        drop(extra_qr);

        let mut xml_qr = conn.query_refs("SELECT '<a>b</a>'::xml AS x", &[]).await?;
        let row = xml_qr.next().await?.expect("expected row");
        assert!(matches!(
            row.get_ref(0).map_err(Error::into_kind),
            Err(RsqlErrorKind::UnsupportedColumnType { .. })
        ));
        drop(xml_qr);

        let mut div_qr = conn
            .query_refs("SELECT 1 / (g - 2) FROM generate_series(1, 5) g", &[])
            .await?;
        while let Ok(row) = div_qr.next().await {
            assert!(row.is_some(), "expected stream error before EOF");
        }
        drop(div_qr);

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_embedded_timetz_json_binding_and_ddl_invalidation() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;

        let _ = conn
            .execute_batch("CREATE TABLE pg_json_ddl (id INT4, doc JSON, docb JSONB);")
            .await?;
        let raw_json = r#"{"ok":true}"#;
        let _ = conn
            .execute_refs(
                "INSERT INTO pg_json_ddl (id, doc, docb) VALUES (?, ?, ?)",
                &[
                    ValueRef::I32(1),
                    ValueRef::Json(raw_json),
                    ValueRef::Json(raw_json),
                ],
            )
            .await?;
        let mut jqr = conn
            .query_refs(
                r#"SELECT doc, docb, '01:02:03+02'::timetz, ARRAY['04:05:06-05'::timetz], (-1)::int4::"char" FROM pg_json_ddl"#,
                &[],
            )
            .await?;
        let jrow = jqr.next().await?.expect("json row");
        assert!(!jrow.is_null(0)?);
        assert_eq!(jrow.get_ref(2)?, ValueRef::Time(civil::time(1, 2, 3, 0)));
        assert_eq!(
            jrow.get_ref(3)?.into_owned(),
            Value::Array(vec![Value::Time(civil::time(4, 5, 6, 0))])
        );
        assert_eq!(jrow.get_ref(4)?, ValueRef::Str("\u{ff}"));
        drop(jqr);

        let _cached_sel = conn.prepare("SELECT * FROM pg_json_ddl").await?;
        let _ = conn
            .execute_refs(
                "ALTER TABLE pg_json_ddl ADD COLUMN extra TEXT DEFAULT 'hi'",
                &[],
            )
            .await?;
        let mut after_ddl = conn.query_refs("SELECT * FROM pg_json_ddl", &[]).await?;
        assert_eq!(after_ddl.schema().len(), 4);
        let drow = after_ddl.next().await?.expect("row after ddl");
        assert_eq!(drow.get_ref(3)?, ValueRef::Str("hi"));
        drop(after_ddl);

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_embedded_typed_row_getters_and_extras_cache() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;

        let sql = r#"
            SELECT
                true::bool,
                2::int2,
                4::int4,
                8::int8,
                16::oid,
                1.5::float4,
                2.5::float8,
                'hi'::text,
                '{"k":1}'::json,
                '{"k":2}'::jsonb,
                '\x6162'::bytea,
                pg_sleep(0),
                B'10'::bit(2),
                NULL::bool,
                NULL::int4,
                NULL::int8,
                NULL::float4,
                NULL::float8,
                NULL::text,
                NULL::bytea,
                NULL::date,
                NULL::time,
                NULL::timetz,
                NULL::timestamp,
                NULL::timestamptz
        "#;
        let mut qr = conn.query_refs(sql, &[]).await?;
        let row = qr.next().await?.expect("row");
        assert_eq!(row.get_bool(0)?, Some(true));
        assert_eq!(row.get_bool(13)?, None);
        assert!(row.get_bool(7).is_err());
        assert_eq!(row.get_i32(1)?, Some(2));
        assert_eq!(row.get_i32(2)?, Some(4));
        assert_eq!(row.get_i32(3)?, Some(8));
        assert_eq!(row.get_i32(14)?, None);
        assert_eq!(row.get_i64(1)?, Some(2));
        assert_eq!(row.get_i64(2)?, Some(4));
        assert_eq!(row.get_i64(3)?, Some(8));
        assert_eq!(row.get_i64(4)?, Some(16));
        assert_eq!(row.get_i64(15)?, None);
        assert!(row.get_i64(7).is_err());
        assert_eq!(row.get_f32(5)?.map(f32::to_bits), Some(1.5f32.to_bits()));
        assert_eq!(row.get_f32(16)?, None);
        assert_eq!(row.get_f32(1)?.map(f32::to_bits), Some(2.0f32.to_bits()));
        assert_eq!(row.get_f64(5)?.map(f64::to_bits), Some(1.5f64.to_bits()));
        assert_eq!(row.get_f64(6)?.map(f64::to_bits), Some(2.5f64.to_bits()));
        assert_eq!(row.get_f64(17)?, None);
        assert_eq!(row.get_f64(1)?.map(f64::to_bits), Some(2.0f64.to_bits()));
        assert_eq!(row.get_str(7)?, Some("hi"));
        assert_eq!(row.get_str(8)?, Some(r#"{"k":1}"#));
        assert_eq!(row.get_str(9)?, Some(r#"{"k": 2}"#));
        assert_eq!(row.get_str(18)?, None);
        assert!(row.get_str(0).is_err());
        assert_eq!(row.get_bytes(10)?, Some(b"ab".as_slice()));
        assert_eq!(row.get_bytes(19)?, None);
        assert!(row.get_bytes(0).is_err());
        assert!(row.is_null(11)?);
        for null_idx in 20..25 {
            assert_eq!(row.get_ref(null_idx)?, ValueRef::Null);
        }
        // Fallback NULL paths on mismatched column types
        assert_eq!(row.get_bool(14)?, None);
        assert_eq!(row.get_i32(13)?, None);
        assert_eq!(row.get_i64(13)?, None);
        assert_eq!(row.get_f32(13)?, None);
        assert_eq!(row.get_f64(13)?, None);
        assert_eq!(row.get_str(13)?, None);
        assert_eq!(row.get_bytes(13)?, None);
        // Read extras column twice to hit OnceLock cache
        assert_eq!(row.get_ref(12)?, ValueRef::Str("10"));
        assert_eq!(row.get_ref(12)?, ValueRef::Str("10"));
        assert!(row.get_bool(99).is_err());

        // Exercise internal helper edge paths directly on live PgRow
        let typed = rsql_driver::TypedQueryResult::current_typed_row(&qr).expect("typed row");
        assert_pg_row_edge_paths(typed)?;
        drop(qr);

        // Exercise PgRowView::replace_row resizing extras buffer from empty
        exercise_pg_replace_row_and_ddl_errors(&mut conn).await?;

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_embedded_typed_null_json_array_timestamp_and_jsonb_ops() -> Result<()> {
        use super::*;
        use rsql_driver::{RawJson, TypedConnectionExt};

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;

        let _ = conn
            .execute_batch(
                "CREATE TABLE param_matrix (
                    id INT4 PRIMARY KEY,
                    i8_col INT8,
                    b_col BOOL,
                    f8_col FLOAT8,
                    num_col NUMERIC,
                    txt_col TEXT,
                    bin_col BYTEA,
                    uid_col UUID,
                    d_col DATE,
                    t_col TIME,
                    dt_col TIMESTAMP,
                    ts_col TIMESTAMPTZ,
                    j_col JSON,
                    jb_col JSONB,
                    i4_arr INT4[],
                    txt_arr TEXT[]
                );",
            )
            .await?;

        let mut null_row = [ValueRef::Null; 16];
        null_row[0] = ValueRef::I32(1);
        let _ = conn
            .execute_refs(
                "INSERT INTO param_matrix VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                &null_row,
            )
            .await?;

        // 2. Timezone-aware Timestamp + ZonedDateTime (+05:30 -> exact UTC), RawJson, Map, Arrays.
        let instant: Timestamp = "2025-06-15T10:00:00Z".parse()?;
        let zoned = instant.to_zoned_datetime(jiff::tz::TimeZone::fixed(jiff::tz::offset(5)));
        let map_val = Value::from(json!({"role": "admin", "level": 3}));
        let i4_arr = vec![Value::I32(10), Value::Null, Value::I32(30)];
        let txt_arr = vec![
            Value::String("a".to_string()),
            Value::String("b".to_string()),
        ];
        let _ = conn
            .execute(
                "INSERT INTO param_matrix (id, ts_col, j_col, jb_col, i4_arr, txt_arr) VALUES (?, ?, ?, ?, ?, ?)",
                (
                    2i32,
                    &zoned,
                    RawJson(r#"{"kind":"raw"}"#),
                    &map_val,
                    &i4_arr,
                    &txt_arr,
                ),
            )
            .await?;

        // Verify TIMESTAMPTZ instant preserved (exact UTC epoch match) and ANY(?) works.
        let filter_ids = vec![Value::I32(1), Value::I32(2)];
        let mut qr = conn
            .query(
                "SELECT id, EXTRACT(EPOCH FROM ts_col)::INT8, i4_arr, txt_arr FROM param_matrix WHERE id = ANY(?) ORDER BY id",
                (&filter_ids,),
            )
            .await?;
        let r1 = qr.next().await?.expect("row 1");
        assert_eq!(r1.get_ref(0)?, ValueRef::I32(1));
        assert!(r1.is_null(1)?);
        assert!(r1.is_null(2)?);
        let r2 = qr.next().await?.expect("row 2");
        assert_eq!(r2.get_ref(0)?, ValueRef::I32(2));
        assert_eq!(r2.get_ref(1)?, ValueRef::I64(instant.as_second()));
        assert_eq!(r2.get_ref(2)?.into_owned(), Value::Array(i4_arr));
        assert_eq!(r2.get_ref(3)?.into_owned(), Value::Array(txt_arr));
        drop(qr);

        // 3. Real PostgreSQL JSONB ?, ?|, ?&, ??, comments, and dollar quotes with ? params.
        let keys_any = vec![
            Value::String("role".to_string()),
            Value::String("none".to_string()),
        ];
        let mut jqr = conn
            .query(
                "SELECT id, $$literal ? tag$$ -- ignore ?\n FROM param_matrix WHERE jb_col ? 'role' AND jb_col ?? ? AND jb_col ?| ? /* nested /* ? */ */ AND id = ?",
                ("level", &keys_any, 2i32),
            )
            .await?;
        let jrow = jqr.next().await?.expect("jsonb match row");
        assert_eq!(jrow.get_ref(0)?, ValueRef::I32(2));
        assert_eq!(jrow.get_ref(1)?, ValueRef::Str("literal ? tag"));
        drop(jqr);

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_embedded_native_transaction_drop_rollback_and_aborted_recovery() -> Result<()> {
        use super::*;
        use rsql_driver::{TransactionExt, TypedConnectionExt, TypedTransactionExt};

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let _ = conn
            .execute("CREATE TABLE pg_tx (id INT4 PRIMARY KEY, name TEXT)", ())
            .await?;

        // Commit + savepoint via TypedTransaction
        let mut tx = conn.begin_transaction().await?;
        let stmt = tx
            .prepare("INSERT INTO pg_tx (id, name) VALUES (?, ?)")
            .await?;
        assert_eq!(tx.execute_prepared(&stmt, (1i32, "committed")).await?, 1);
        // Second prepare hits statement_cache
        let _stmt_cached = tx
            .prepare("INSERT INTO pg_tx (id, name) VALUES (?, ?)")
            .await?;
        // Prepared SELECT (cached) and external uncached Statement (with and without schema)
        let sel_stmt = tx.prepare("SELECT name FROM pg_tx WHERE id = ?").await?;
        // Hit cached entry in both query_prepared and query_refs, plus cached SQL in execute_refs
        let mut pqr = tx.query_prepared(&sel_stmt, (1i32,)).await?;
        assert_eq!(
            pqr.next().await?.expect("row").get_str(0)?,
            Some("committed")
        );
        drop(pqr);
        let mut cqr = tx
            .query("SELECT name FROM pg_tx WHERE id = ?", (1i32,))
            .await?;
        assert_eq!(
            cqr.next().await?.expect("row").get_str(0)?,
            Some("committed")
        );
        drop(cqr);
        let ins_sp = tx
            .execute("INSERT INTO pg_tx (id, name) VALUES (?, ?)", (9i32, "tmp"))
            .await?;
        assert_eq!(ins_sp, 1);
        let _ = tx
            .execute("DELETE FROM pg_tx WHERE id = ?", (9i32,))
            .await?;
        // Clear cache via DDL inside tx and exercise external uncached Statements
        exercise_pg_tx_ddl_and_external_statements(&mut tx).await?;
        tx.savepoint("sp1").await?;
        let _ = tx
            .execute("INSERT INTO pg_tx (id, name) VALUES (?, ?)", (2i32, "sp"))
            .await?;
        tx.rollback_to_savepoint("sp1").await?;
        tx.release_savepoint("sp1").await?;
        let count: (i64,) = tx.query_one_as("SELECT COUNT(*) FROM pg_tx", ()).await?;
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
            .execute("INSERT INTO pg_tx (id, name) VALUES (?, ?)", (3i32, "rb"))
            .await?;
        dtx.rollback().await?;
        assert!(!conn.is_dirty());

        // Drop uncommitted transaction -> dirty -> reset rolls back
        let mut tx = conn.begin_transaction().await?;
        let _ = tx
            .execute("INSERT INTO pg_tx (id, name) VALUES (?, ?)", (4i32, "drop"))
            .await?;
        drop(tx);
        assert!(conn.is_dirty());
        conn.reset().await?;
        assert!(!conn.is_dirty());

        // Drop transaction in aborted (25P02) state -> reset recovers cleanly
        let mut tx = conn.begin_transaction().await?;
        assert!(tx.prepare("SELECT * FROM no_such_pg_tx_tbl").await.is_err());
        let bad_stmt = Statement::new(
            "INSERT INTO pg_tx (id, name) VALUES ($1, $2)",
            ResultSchema::empty(),
        );
        assert!(tx.execute_prepared(&bad_stmt, (1i32, "dup")).await.is_err());
        drop(tx);
        assert!(conn.is_dirty());
        conn.reset().await?;
        assert!(!conn.is_dirty());

        let rows: Vec<(i32, String)> = conn
            .query_as("SELECT id, name FROM pg_tx ORDER BY id", ())
            .await?;
        assert_eq!(rows, vec![(1, "committed".to_string())]);

        conn.close().await?;
        assert!(conn.begin_transaction().await.is_err());
        Ok(())
    }

    #[expect(clippy::expect_used, reason = "test helper requires a result row")]
    async fn exercise_pg_tx_ddl_and_external_statements(
        tx: &mut super::PostgreSqlTransaction<'_>,
    ) -> Result<()> {
        use super::*;
        use rsql_driver::TypedTransactionExt;

        let ext_schema = Statement::with_rewritten_sql(
            "SELECT name FROM pg_tx WHERE id = ?",
            "SELECT name FROM pg_tx WHERE id = $1",
            ResultSchema::from_names(["name"]),
        );
        let ddl_stmt = Statement::new(
            "CREATE TEMP TABLE pg_tx_ddl (x INT4)",
            ResultSchema::empty(),
        );
        let _ = tx.execute_prepared(&ddl_stmt, ()).await?;
        let _ = tx.execute("DROP TABLE pg_tx_ddl", ()).await?;
        let mut ext_qr = tx.query_prepared(&ext_schema, (999i32,)).await?;
        assert!(ext_qr.next().await?.is_none());
        drop(ext_qr);
        let ext_empty = Statement::with_rewritten_sql(
            "SELECT id FROM pg_tx WHERE id = ?",
            "SELECT id FROM pg_tx WHERE id = $1",
            ResultSchema::empty(),
        );
        let mut ext_qr2 = tx.query_prepared(&ext_empty, (1i32,)).await?;
        let row = ext_qr2.next().await?.expect("expected row");
        assert_eq!(row.get_i32(0)?, Some(1));
        drop(ext_qr2);
        Ok(())
    }

    #[tokio::test]
    async fn test_embedded_decoder_cache_populated_on_query_miss() -> Result<()> {
        use super::*;
        use rsql_driver::{RowExt, TypedConnectionExt};

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let _ = conn
            .execute_batch(
                "CREATE TABLE pg_cache_t (id INT4, label TEXT); INSERT INTO pg_cache_t VALUES (1, 'one'), (2, 'two');",
            )
            .await?;

        let sql = "SELECT id, label FROM pg_cache_t WHERE id = ?";
        let key = convert_to_numbered_placeholders(sql);
        assert!(conn.statement_cache.get(key.as_ref()).is_none());

        let mut qr1 = conn.query(sql, (1i32,)).await?;
        let r1 = qr1.next().await?.expect("row 1");
        assert_eq!(r1.get::<i32>(0)?, 1);
        assert_eq!(r1.get::<&str>(1)?, "one");
        drop(qr1);

        let cached = conn
            .statement_cache
            .get(key.as_ref())
            .expect("decoder cache populated on miss");
        assert_eq!(cached.decoders.len(), 2);

        // Second execution hits the cache (fast path without row-0 prefetch).
        let mut qr2 = conn.query(sql, (2i32,)).await?;
        let r2 = qr2.next().await?.expect("row 2");
        assert_eq!(r2.get::<i32>(0)?, 2);
        assert_eq!(r2.get::<&str>(1)?, "two");
        drop(qr2);

        // Cross-connection Statement (prepared elsewhere / not in this connection's cache)
        // populates cache on first query_prepared execution.
        let external_stmt = Statement::with_rewritten_sql(
            "SELECT label FROM pg_cache_t WHERE id = ?",
            "SELECT label FROM pg_cache_t WHERE id = $1",
            ResultSchema::from_names(["label"]),
        );
        assert!(
            conn.statement_cache
                .get(external_stmt.effective_sql())
                .is_none()
        );
        let mut qr3 = conn.query_prepared(&external_stmt, (1i32,)).await?;
        assert_eq!(qr3.next().await?.expect("row 3").get::<&str>(0)?, "one");
        drop(qr3);
        assert!(
            conn.statement_cache
                .get(external_stmt.effective_sql())
                .is_some_and(|entry| entry.decoders.len() == 1)
        );

        // Zero-row miss does not populate empty decoders; DDL via query invalidates cache.
        let mut empty_qr = conn
            .query("SELECT id FROM pg_cache_t WHERE id = 999", ())
            .await?;
        assert!(empty_qr.next().await?.is_none());
        drop(empty_qr);

        let mut ddl_qr = conn.query("CREATE TABLE pg_qddl (id INT)", ()).await?;
        assert!(ddl_qr.next().await?.is_none());
        drop(ddl_qr);
        assert!(conn.statement_cache.get(key.as_ref()).is_none());

        conn.close().await?;
        assert!(conn.query("SELECT 1", ()).await.is_err());
        Ok(())
    }

    fn assert_pg_row_edge_paths(typed: &crate::results::PgRowView) -> Result<()> {
        use super::*;
        assert!(!crate::results::schema_matches_pg_columns(
            &ResultSchema::empty(),
            &[],
            sqlx::Row::columns(typed.raw_row()),
        ));
        assert_eq!(
            crate::results::decode_extra_value(typed.raw_row(), 0, PgColKind::Int4)?,
            None
        );
        assert!(crate::results::decode_opt::<i32>(typed.raw_row(), 99).is_err());
        assert!(crate::results::decode_opt::<uuid::Uuid>(typed.raw_row(), 7).is_err());
        assert!(typed.get_or_decode_extra(99, PgColKind::Bit).is_err());
        assert!(typed.decode_raw_json(99, false).is_err());
        assert!(typed.decode_raw_json(10, true).is_err());
        Ok(())
    }

    async fn exercise_pg_replace_row_and_ddl_errors(conn: &mut super::Connection) -> Result<()> {
        use super::*;
        let mut r1 = conn.query_refs("SELECT 1::int4", &[]).await?;
        assert!(r1.next().await?.is_some());
        drop(r1);
        assert_pg_replace_row_extras(conn).await;

        // Prepared DDL statement invalidating statement cache + error paths
        let ddl_stmt = Statement::new("CREATE TABLE pg_prep_ddl (id INT)", ResultSchema::empty());
        let _ = conn.execute_prepared_refs(&ddl_stmt, &[]).await?;
        assert!(conn.execute_refs("CREATE TABLE (bad", &[]).await.is_err());
        assert!(
            conn.execute_refs(
                "INSERT INTO pg_prep_ddl VALUES (1 / ?)",
                &[ValueRef::I32(0)]
            )
            .await
            .is_err()
        );
        assert!(
            conn.execute_refs("INSERT INTO no_such_table VALUES (1)", &[])
                .await
                .is_err()
        );
        assert!(
            conn.query_refs("SELECT * FROM no_such_table", &[])
                .await
                .is_err()
        );
        let bad_prep = Statement::new("CREATE TABLE (bad", ResultSchema::empty());
        assert!(conn.execute_prepared_refs(&bad_prep, &[]).await.is_err());
        Ok(())
    }

    #[expect(
        clippy::expect_used,
        reason = "test helper asserts embedded PostgreSQL query succeeds"
    )]
    async fn assert_pg_replace_row_extras(conn: &mut super::Connection) {
        use super::*;
        let pg = conn.inner.as_mut().expect("open pg connection");
        let changed = sqlx::query("SELECT 7::int4 AS updated")
            .fetch_one(&mut *pg)
            .await
            .expect("changed row");
        let mut rows = PostgreSqlQueryResult::new(
            ResultSchema::empty(),
            Arc::from([]),
            false,
            Some(changed),
            None,
        );
        let row = rows.next().await.expect("advance").expect("row");
        assert_eq!(row.get_i32(0).expect("value"), Some(7));
        assert_eq!(row.schema().column_names().collect::<Vec<_>>(), ["updated"]);
        let first_raw = sqlx::query("SELECT 1::int4")
            .fetch_one(&mut *pg)
            .await
            .expect("first raw");
        let second_raw = sqlx::query("SELECT B'10'::bit(2)")
            .fetch_one(&mut *pg)
            .await
            .expect("second raw");
        let mut view = crate::results::PgRowView::new(
            first_raw,
            ResultSchema::from_names(["b"]),
            Arc::from([PgColKind::Bit]),
            false,
        );
        view.replace_row(second_raw, true);
        assert_eq!(view.get_ref(0).expect("bit value"), ValueRef::Str("10"));
    }

    #[test]
    fn test_pg_parameter_type_validation() {
        use super::*;

        assert!(PgNull::compatible(&PgTypeInfo::with_name("text")));
        assert!(value_to_i16(&Value::I32(1)).is_err());
        assert!(value_to_i32(&Value::I64(1)).is_err());
        assert!(value_to_i64(&Value::F64(1.0)).is_err());
        let invalid = Value::map([(Value::Array(vec![]), Value::Null)].into());
        assert!(bind_pg_params(&[invalid.as_ref()]).is_err());
        assert!(bind_pg_params(&[ValueRef::Array(&[invalid])]).is_err());
    }

    #[test]
    fn test_bind_pg_array_all_element_kinds() -> Result<()> {
        use super::*;

        let ts: Timestamp = "2025-06-15T10:00:00Z".parse()?;
        let arrays: Vec<Vec<Value>> = vec![
            vec![],
            vec![Value::Null],
            vec![Value::Bool(true), Value::Null],
            vec![Value::I8(-1), Value::I16(2), Value::U8(3)],
            vec![Value::I8(-1), Value::U8(1), Value::I32(3)],
            vec![
                Value::I8(-1),
                Value::I16(-2),
                Value::U8(1),
                Value::U16(2),
                Value::I64(3),
            ],
            vec![Value::I16(1), Value::I32(2), Value::U16(3)],
            vec![Value::I32(1), Value::I64(2), Value::U32(3), Value::U64(4)],
            vec![Value::F32(1.5), Value::Null],
            vec![Value::F32(1.5), Value::F64(2.5)],
            vec![Value::Bytes(vec![1, 2]), Value::Null],
            vec![Value::Decimal(rust_decimal::Decimal::new(123, 2))],
            vec![Value::Date(civil::date(2025, 1, 2))],
            vec![Value::Time(civil::time(3, 4, 5, 0))],
            vec![Value::DateTime(civil::datetime(2025, 1, 2, 3, 4, 5, 0))],
            vec![Value::Timestamp(ts)],
            vec![Value::Uuid(uuid::Uuid::nil())],
            vec![Value::from(json!({"a": 1}))],
            vec![Value::String("hi".to_string()), Value::I32(1)],
        ];
        for arr in &arrays {
            let _args = bind_pg_params(&[ValueRef::Array(arr)])?;
        }
        assert!(bind_pg_params(&[ValueRef::Array(&[Value::U64(u64::MAX)])]).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_embedded_rollback_and_query_ddl_cache_invalidation() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let _ = conn
            .execute_batch(
                "CREATE TABLE rb_pg (id INT4, label TEXT);
                 INSERT INTO rb_pg VALUES (1, 'base');",
            )
            .await?;

        // 1. Transactional ALTER TABLE + prepare + ROLLBACK must not trigger 0A000.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn
            .execute_refs("ALTER TABLE rb_pg ADD COLUMN extra TEXT DEFAULT 'tmp'", &[])
            .await?;
        let _ = conn.prepare("SELECT * FROM rb_pg").await?;
        let mut in_tx = conn.query_refs("SELECT * FROM rb_pg", &[]).await?;
        assert_eq!(in_tx.schema().len(), 3);
        let _ = in_tx.next().await?;
        drop(in_tx);
        let _ = conn.execute_refs("ROLLBACK", &[]).await?;

        let mut after_rb = conn.query_refs("SELECT * FROM rb_pg", &[]).await?;
        assert_eq!(
            after_rb.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "label"]
        );
        let row = after_rb.next().await?.expect("row after rollback");
        assert_eq!(
            row.to_owned_values()?,
            vec![Value::I32(1), Value::String("base".to_string())]
        );
        drop(after_rb);

        // 2. ROLLBACK TO SAVEPOINT invalidates cached schema.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn.execute_refs("SAVEPOINT sp1", &[]).await?;
        let _ = conn
            .execute_refs("ALTER TABLE rb_pg ADD COLUMN sp_col INT4 DEFAULT 7", &[])
            .await?;
        let _ = conn.prepare("SELECT * FROM rb_pg").await?;
        let _ = conn.execute_refs("ROLLBACK TO SAVEPOINT sp1", &[]).await?;
        let mut after_sp = conn.query_refs("SELECT * FROM rb_pg", &[]).await?;
        assert_eq!(after_sp.schema().len(), 2);
        let _ = after_sp.next().await?;
        drop(after_sp);
        let _ = conn.execute_refs("COMMIT", &[]).await?;

        // 3. ROLLBACK after an aborted transaction recovers cleanly.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        assert!(conn.execute_refs("SELECT 1 / 0", &[]).await.is_err());
        let _ = conn.execute_refs("ROLLBACK", &[]).await?;

        // 4. SELECT ... INTO TEMP executed via query_refs invalidates cached statement/plan.
        let _ = conn.prepare("SELECT id, label FROM rb_pg").await?;
        let mut before_into = conn.query_refs("SELECT id, label FROM rb_pg", &[]).await?;
        assert_eq!(
            before_into.next().await?.expect("row").get_ref(1)?,
            ValueRef::Str("base")
        );
        drop(before_into);

        let mut into_qr = conn
            .query_refs(
                "SELECT 9::INT4 AS id, 'shadow'::TEXT AS label INTO TEMP rb_pg",
                &[],
            )
            .await?;
        assert!(into_qr.next().await?.is_none());
        drop(into_qr);

        let mut after_into = conn.query_refs("SELECT id, label FROM rb_pg", &[]).await?;
        let shadow_row = after_into.next().await?.expect("shadow row");
        assert_eq!(shadow_row.get_ref(0)?, ValueRef::I32(9));
        assert_eq!(shadow_row.get_ref(1)?, ValueRef::Str("shadow"));
        drop(after_into);

        // 5. Prepared SELECT ... INTO TEMP executed via query_prepared_refs also invalidates.
        let _ = conn
            .execute_batch(
                "CREATE TABLE rb_pg2 (id INT4, label TEXT);
                 INSERT INTO rb_pg2 VALUES (1, 'orig');",
            )
            .await?;
        let into_stmt = conn
            .prepare("SELECT 10::INT4 AS id, 'prep'::TEXT AS label INTO TEMP rb_pg2")
            .await?;
        let _ = conn.prepare("SELECT id, label FROM rb_pg2").await?;
        let mut prep_into_qr = conn.query_prepared_refs(&into_stmt, &[]).await?;
        assert!(prep_into_qr.next().await?.is_none());
        drop(prep_into_qr);
        assert!(conn.statement_cache.is_empty());
        let mut after_prep_into = conn.query_refs("SELECT id, label FROM rb_pg2", &[]).await?;
        assert_eq!(
            after_prep_into.next().await?.expect("row").get_ref(1)?,
            ValueRef::Str("prep")
        );
        drop(after_prep_into);

        // 6. EXPLAIN ANALYZE CREATE TABLE ... AS via query_refs is not cached and invalidates.
        let mut explain_qr = conn
            .query_refs(
                "EXPLAIN ANALYZE CREATE TABLE explain_pg AS SELECT 1 AS v",
                &[],
            )
            .await?;
        assert!(explain_qr.next().await?.is_some());
        drop(explain_qr);
        assert!(conn.statement_cache.is_empty());

        conn.close().await?;
        Ok(())
    }

    async fn assert_base_commit_pg(conn: &mut super::Connection) -> Result<()> {
        use super::*;

        assert!(conn.statement_cache.is_empty());
        let prepared = conn.prepare("SELECT * FROM commit_pg").await?;
        assert_eq!(
            prepared.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "label"]
        );
        let mut qr = conn.query_refs("SELECT * FROM commit_pg", &[]).await?;
        assert_eq!(
            qr.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "label"]
        );
        let values = qr.next().await?.map(Row::to_owned_values).transpose()?;
        assert_eq!(
            values,
            Some(vec![Value::I32(1), Value::String("base".to_string())])
        );
        assert!(qr.next().await?.is_none());
        drop(qr);
        Ok(())
    }

    async fn run_on_commit_drop_via_sql_tx_pg(conn: &mut super::Connection) -> Result<()> {
        use super::*;
        use rsql_driver::SqlTransaction;

        let mut dyn_conn = DynConnectionRef(conn);
        let mut tx = SqlTransaction::begin(&mut dyn_conn).await?;
        let _ = tx
            .execute(
                "CREATE TEMP TABLE commit_pg (id INT4, label TEXT, extra INT4) ON COMMIT DROP",
                (),
            )
            .await?;
        let _ = tx
            .execute("INSERT INTO commit_pg VALUES (3, 'tx_temp', 100)", ())
            .await?;
        let mut tx_qr = tx.query("SELECT * FROM commit_pg", ()).await?;
        assert_eq!(tx_qr.schema().len(), 3);
        let label = tx_qr.next().await?.map(|row| row.get_ref(1)).transpose()?;
        assert_eq!(label, Some(ValueRef::Str("tx_temp")));
        drop(tx_qr);
        tx.commit().await
    }

    #[tokio::test]
    async fn test_embedded_commit_and_end_cache_invalidation() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let _ = conn
            .execute_batch(
                "CREATE TABLE commit_pg (id INT4, label TEXT);
                 INSERT INTO commit_pg VALUES (1, 'base');",
            )
            .await?;

        // 1. CREATE TEMP TABLE ... ON COMMIT DROP + COMMIT invalidates cached schema/plan.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn
            .execute_refs(
                "CREATE TEMP TABLE commit_pg (id INT4, label TEXT, extra INT4) ON COMMIT DROP",
                &[],
            )
            .await?;
        let _ = conn
            .execute_refs("INSERT INTO commit_pg VALUES (2, 'temp', 99)", &[])
            .await?;
        let temp_stmt = conn.prepare("SELECT * FROM commit_pg").await?;
        assert_eq!(temp_stmt.schema().len(), 3);
        let mut temp_qr = conn.query_refs("SELECT * FROM commit_pg", &[]).await?;
        assert_eq!(temp_qr.schema().len(), 3);
        assert_eq!(
            temp_qr.next().await?.expect("temp row").get_ref(1)?,
            ValueRef::Str("temp")
        );
        drop(temp_qr);
        let _ = conn.execute_refs("COMMIT", &[]).await?;
        assert_base_commit_pg(&mut conn).await?;

        // 2. Same ON COMMIT DROP workflow via SqlTransaction::commit without prior prepare.
        run_on_commit_drop_via_sql_tx_pg(&mut conn).await?;
        assert!(conn.statement_cache.is_empty());
        let mut after_tx_qr = conn.query_refs("SELECT * FROM commit_pg", &[]).await?;
        assert_eq!(
            after_tx_qr.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "label"]
        );
        assert_eq!(
            after_tx_qr.next().await?.expect("base row").get_ref(1)?,
            ValueRef::Str("base")
        );
        drop(after_tx_qr);

        // 3. Aborted-transaction DDL + COMMIT silently rolls back and invalidates caches.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn
            .execute_refs(
                "ALTER TABLE commit_pg ADD COLUMN extra TEXT DEFAULT 'tmp'",
                &[],
            )
            .await?;
        assert_eq!(
            conn.prepare("SELECT * FROM commit_pg")
                .await?
                .schema()
                .len(),
            3
        );
        let mut in_tx = conn.query_refs("SELECT * FROM commit_pg", &[]).await?;
        assert_eq!(in_tx.schema().len(), 3);
        let _ = in_tx.next().await?;
        drop(in_tx);
        assert!(conn.execute_refs("SELECT 1 / 0", &[]).await.is_err());
        let _ = conn.execute_refs("COMMIT", &[]).await?;
        assert_base_commit_pg(&mut conn).await?;

        // 4. Aborted-transaction DDL + END silently rolls back and invalidates caches.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn
            .execute_refs(
                "CREATE TEMP TABLE commit_pg (id INT4, label TEXT, extra INT4)",
                &[],
            )
            .await?;
        assert_eq!(
            conn.prepare("SELECT * FROM commit_pg")
                .await?
                .schema()
                .len(),
            3
        );
        let mut in_tx_end = conn.query_refs("SELECT * FROM commit_pg", &[]).await?;
        assert_eq!(in_tx_end.schema().len(), 3);
        assert!(in_tx_end.next().await?.is_none());
        drop(in_tx_end);
        assert!(conn.execute_refs("SELECT 1 / 0", &[]).await.is_err());
        let _ = conn.execute_refs("END", &[]).await?;
        assert_base_commit_pg(&mut conn).await?;

        conn.close().await?;
        Ok(())
    }

    #[test]
    fn test_finished_transaction_rejects_reuse() {
        let mut dirty = false;
        let mut cache = super::StatementCache::new(1);
        let mut tx = super::PostgreSqlTransaction {
            tx: None,
            statement_cache: &mut cache,
            dirty: &mut dirty,
            finished: true,
        };
        assert!(tx.conn_mut().is_err());
        assert!(tx.conn_and_cache().is_err());
        assert!(tx.take_tx().is_err());
        drop(tx);
        assert!(!dirty);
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

    #[test]
    fn test_reject_incompatible_pg_array_elements() {
        use super::*;
        for kind in [
            PgArrayElemKind::Bool,
            PgArrayElemKind::Float4,
            PgArrayElemKind::Float8,
            PgArrayElemKind::Bytes,
            PgArrayElemKind::Decimal,
            PgArrayElemKind::Date,
            PgArrayElemKind::Time,
            PgArrayElemKind::DateTime,
            PgArrayElemKind::Timestamp,
            PgArrayElemKind::Uuid,
        ] {
            let mut args = PgArguments::default();
            let invalid = [Value::Null, Value::String("invalid".to_string())];
            assert!(bind_pg_array_as(&mut args, &invalid, Some(kind)).is_err());
            assert_eq!(args.len(), 0);
        }
    }

    #[test]
    fn embedded_settings_preserve_user_options() -> Result<()> {
        use super::*;
        let url = format!("{DATABASE_URL}&version=15&installation_dir=pg-test");
        let parameters = Url::parse(&url)?.query_pairs().into_owned().collect();
        let settings = embedded_settings(&url, &parameters, Some("override".to_string()))?;
        assert_eq!(settings.version.to_string(), "^15");
        assert_eq!(settings.installation_dir, std::path::Path::new("pg-test"));
        assert_eq!(settings.password, "override");
        Ok(())
    }
}
