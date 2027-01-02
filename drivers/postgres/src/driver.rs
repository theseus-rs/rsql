use crate::results::{PgColKind, PostgresQueryResult, build_schema_and_decoders};
use crate::tls::{TlsConfig, connect_with_tls};
use postgresql_embedded::{PostgreSQL, Status};
use rsql_driver::{
    BoxFuture, DynConnectionRef, DynTransaction, Error, Metadata, Result, ResultSchema, Statement,
    StatementCache, StatementMetadata, Transaction, TypedConnection, TypedDriver, TypedTransaction,
    ValueRef, convert_to_numbered_placeholders, default_match_statement, may_invalidate_schema,
    percent_decode, redact_url, validate_savepoint_name,
};
use rsql_driver_postgresql::{
    build_embedded_bootstrap_url, build_embedded_database_url, build_embedded_settings,
    sanitize_embedded_error, sanitize_embedded_error_with_secrets, stop_and_drop_embedded,
};
use sqlparser::ast::Statement as SqlStatement;
use sqlparser::dialect::{Dialect, PostgreSqlDialect};
use std::fmt;
use std::sync::Arc;
use tokio_postgres::error::SqlState;
use tokio_postgres::types::private::BytesMut;
use tokio_postgres::types::{IsNull, Kind, ToSql as PgToSql, Type};
use tokio_postgres::{Client, Statement as PgStatement};
use tracing::debug;
use url::Url;

static POSTGRESQL_SETUP_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Debug)]
struct CachedPgStatement {
    statement: PgStatement,
    schema: Arc<ResultSchema>,
    decoders: Arc<[PgColKind]>,
    has_extras: bool,
}

/// Zero-copy adapter binding a borrowed [`ValueRef`] directly into `tokio-postgres`.
#[derive(Debug)]
struct PgParam<'a>(ValueRef<'a>);

fn write_pg_json_bytes(
    ty: &Type,
    raw: &[u8],
    out: &mut BytesMut,
) -> core::result::Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
    match *ty {
        Type::JSONB => {
            out.extend_from_slice(&[1]);
            out.extend_from_slice(raw);
            Ok(IsNull::No)
        }
        Type::JSON => {
            out.extend_from_slice(raw);
            Ok(IsNull::No)
        }
        _ => std::str::from_utf8(raw)?.to_sql_checked(ty, out),
    }
}

impl PgToSql for PgParam<'_> {
    fn to_sql(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> core::result::Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        match &self.0 {
            ValueRef::Null => Ok(IsNull::Yes),
            ValueRef::Bool(v) => v.to_sql_checked(ty, out),
            ValueRef::I8(v) => match *ty {
                Type::INT4 => i32::from(*v).to_sql_checked(ty, out),
                Type::INT8 => i64::from(*v).to_sql_checked(ty, out),
                _ => i16::from(*v).to_sql_checked(ty, out),
            },
            ValueRef::I16(v) => match *ty {
                Type::INT4 => i32::from(*v).to_sql_checked(ty, out),
                Type::INT8 => i64::from(*v).to_sql_checked(ty, out),
                _ => v.to_sql_checked(ty, out),
            },
            ValueRef::I32(v) => match *ty {
                Type::INT8 => i64::from(*v).to_sql_checked(ty, out),
                Type::INT2 => i16::try_from(*v)?.to_sql_checked(ty, out),
                _ => v.to_sql_checked(ty, out),
            },
            ValueRef::I64(v) => match *ty {
                Type::INT4 => i32::try_from(*v)?.to_sql_checked(ty, out),
                Type::INT2 => i16::try_from(*v)?.to_sql_checked(ty, out),
                _ => v.to_sql_checked(ty, out),
            },
            ValueRef::U8(v) => match *ty {
                Type::INT4 => i32::from(*v).to_sql_checked(ty, out),
                Type::INT8 => i64::from(*v).to_sql_checked(ty, out),
                _ => i16::from(*v).to_sql_checked(ty, out),
            },
            ValueRef::U16(v) => match *ty {
                Type::INT8 => i64::from(*v).to_sql_checked(ty, out),
                Type::INT2 => i16::try_from(*v)?.to_sql_checked(ty, out),
                _ => i32::from(*v).to_sql_checked(ty, out),
            },
            ValueRef::U32(v) => match *ty {
                Type::OID => v.to_sql_checked(ty, out),
                Type::INT4 => i32::try_from(*v)
                    .map_err(|error| {
                        format!("u32 parameter {v} exceeds PostgreSQL INT4 range: {error}")
                    })?
                    .to_sql_checked(ty, out),
                _ => i64::from(*v).to_sql_checked(ty, out),
            },
            ValueRef::U64(v) => {
                let signed = i64::try_from(*v).map_err(|error| {
                    format!("u64 parameter {v} exceeds PostgreSQL BIGINT range: {error}")
                })?;
                signed.to_sql_checked(ty, out)
            }
            ValueRef::F32(v) => match *ty {
                Type::FLOAT8 => f64::from(*v).to_sql_checked(ty, out),
                _ => v.to_sql_checked(ty, out),
            },
            ValueRef::F64(v) => v.to_sql_checked(ty, out),
            ValueRef::Str(v) => match *ty {
                Type::JSON | Type::JSONB => write_pg_json_bytes(ty, v.as_bytes(), out),
                _ => v.to_sql_checked(ty, out),
            },
            ValueRef::Json(raw) => write_pg_json_bytes(ty, raw.as_bytes(), out),
            ValueRef::Bytes(v) => v.to_sql_checked(ty, out),
            ValueRef::Decimal(v) => v.to_sql_checked(ty, out),
            ValueRef::Date(v) => v.to_sql_checked(ty, out),
            ValueRef::Time(v) => v.to_sql_checked(ty, out),
            ValueRef::DateTime(v) => match *ty {
                Type::TIMESTAMPTZ => {
                    let ts = jiff::tz::Offset::UTC.to_timestamp(*v)?;
                    ts.to_sql_checked(ty, out)
                }
                _ => v.to_sql_checked(ty, out),
            },
            ValueRef::Timestamp(ts) => match *ty {
                Type::TIMESTAMPTZ => ts.to_sql_checked(ty, out),
                Type::TIMESTAMP => jiff::tz::Offset::UTC
                    .to_datetime(*ts)
                    .to_sql_checked(ty, out),
                _ => ts.to_string().to_sql_checked(ty, out),
            },
            ValueRef::Uuid(v) => v.to_sql_checked(ty, out),
            ValueRef::Array(items) => {
                if matches!(ty.kind(), Kind::Array(_)) {
                    let elems: Vec<Self> = items.iter().map(|item| Self(item.as_ref())).collect();
                    elems.to_sql_checked(ty, out)
                } else if matches!(*ty, Type::JSON | Type::JSONB) {
                    let encoded = serde_json::to_vec(&self.0)?;
                    write_pg_json_bytes(ty, &encoded, out)
                } else {
                    self.0.to_string().to_sql_checked(ty, out)
                }
            }
            ValueRef::Map(_) => {
                let encoded = serde_json::to_vec(&self.0)?;
                write_pg_json_bytes(ty, &encoded, out)
            }
            other => other.to_string().to_sql_checked(ty, out),
        }
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn to_sql_checked(
        &self,
        ty: &Type,
        out: &mut BytesMut,
    ) -> core::result::Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        self.to_sql(ty, out)
    }
}

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "postgres"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        let password = parsed_url
            .password()
            .map(|pw| percent_decode(pw).into_owned());
        Connection::new(url, password).await
    }
}

rsql_driver::impl_dyn_driver!(Driver);

pub struct Connection {
    url: String,
    postgresql: Option<PostgreSQL>,
    client: Option<Client>,
    statement_cache: StatementCache<String, Arc<CachedPgStatement>>,
    dirty: bool,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .field("dirty", &self.dirty)
            .finish_non_exhaustive()
    }
}

/// Driver-native `PostgreSQL` transaction wrapping `tokio_postgres::Transaction<'c>`.
///
/// Dropping a [`PgTransaction`] without calling [`commit`](TypedTransaction::commit) or
/// [`rollback`](TypedTransaction::rollback) queues a `ROLLBACK` on the `tokio-postgres`
/// connection task and synchronously marks the parent [`Connection`] dirty so
/// [`PooledConnection`](rsql_driver::PooledConnection) verifies cleanup or evicts it on return.
pub struct PgTransaction<'c> {
    tx: Option<tokio_postgres::Transaction<'c>>,
    statement_cache: &'c mut StatementCache<String, Arc<CachedPgStatement>>,
    dirty: &'c mut bool,
    finished: bool,
}

impl fmt::Debug for PgTransaction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PgTransaction")
            .field("active", &self.tx.is_some())
            .field("finished", &self.finished)
            .finish_non_exhaustive()
    }
}

impl Drop for PgTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            *self.dirty = true;
            self.statement_cache.clear();
        }
    }
}

impl<'c> PgTransaction<'c> {
    fn tx_ref(&self) -> Result<&tokio_postgres::Transaction<'c>> {
        self.tx
            .as_ref()
            .ok_or_else(|| Error::connection("PostgreSQL transaction is already finished"))
    }

    fn take_tx(&mut self) -> Result<tokio_postgres::Transaction<'c>> {
        self.tx
            .take()
            .ok_or_else(|| Error::connection("PostgreSQL transaction is already finished"))
    }

    async fn prepare_and_cache(&mut self, sql: &str) -> Result<Arc<CachedPgStatement>> {
        let statement = self.tx_ref()?.prepare(sql).await.map_err(map_pg_error)?;
        let (schema, decoders, has_extras) = build_schema_and_decoders(statement.columns());
        let cached = Arc::new(CachedPgStatement {
            statement,
            schema,
            decoders,
            has_extras,
        });
        self.statement_cache
            .insert(sql.to_string(), Arc::clone(&cached));
        Ok(cached)
    }

    async fn execute_sql(&mut self, sql: &str, params: &[ValueRef<'_>]) -> Result<u64> {
        if let Some(cached) = self.statement_cache.get(sql).cloned() {
            return match self
                .tx_ref()?
                .execute_raw(&cached.statement, params.iter().copied().map(PgParam))
                .await
            {
                Ok(rows) => Ok(rows),
                Err(error) => {
                    if is_cached_plan_invalid(&error) {
                        let _ = self.statement_cache.remove(sql);
                    }
                    Err(map_pg_error(error))
                }
            };
        }

        if may_invalidate_schema(sql) {
            self.statement_cache.clear();
            let tx = self.tx_ref()?;
            let statement = tx.prepare(sql).await.map_err(map_pg_error)?;
            return tx
                .execute_raw(&statement, params.iter().copied().map(PgParam))
                .await
                .map_err(map_pg_error);
        }

        let cached = self.prepare_and_cache(sql).await?;
        self.tx_ref()?
            .execute_raw(&cached.statement, params.iter().copied().map(PgParam))
            .await
            .map_err(map_pg_error)
    }

    async fn query_sql<'t>(
        &'t mut self,
        sql: &str,
        params: &[ValueRef<'_>],
    ) -> Result<PostgresQueryResult<'t>> {
        if let Some(cached) = self.statement_cache.get(sql).cloned() {
            let row_stream = match self
                .tx_ref()?
                .query_raw(&cached.statement, params.iter().copied().map(PgParam))
                .await
            {
                Ok(stream) => stream,
                Err(error) => {
                    if is_cached_plan_invalid(&error) {
                        let _ = self.statement_cache.remove(sql);
                    }
                    return Err(map_pg_error(error));
                }
            };
            return Ok(PostgresQueryResult::new(
                Arc::clone(&cached.schema),
                Arc::clone(&cached.decoders),
                cached.has_extras,
                row_stream,
            ));
        }

        if may_invalidate_schema(sql) {
            self.statement_cache.clear();
            let tx = self.tx_ref()?;
            let statement = tx.prepare(sql).await.map_err(map_pg_error)?;
            let (schema, decoders, has_extras) = build_schema_and_decoders(statement.columns());
            let row_stream = tx
                .query_raw(&statement, params.iter().copied().map(PgParam))
                .await
                .map_err(map_pg_error)?;
            return Ok(PostgresQueryResult::new(
                schema, decoders, has_extras, row_stream,
            ));
        }

        let cached = self.prepare_and_cache(sql).await?;
        let row_stream = self
            .tx_ref()?
            .query_raw(&cached.statement, params.iter().copied().map(PgParam))
            .await
            .map_err(map_pg_error)?;
        Ok(PostgresQueryResult::new(
            Arc::clone(&cached.schema),
            Arc::clone(&cached.decoders),
            cached.has_extras,
            row_stream,
        ))
    }
}

impl TypedTransaction for PgTransaction<'_> {
    type QueryResult<'t>
        = PostgresQueryResult<'t>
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
        self.execute_sql(rewritten.as_ref(), params).await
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
        self.query_sql(rewritten.as_ref(), params).await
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
        if may_invalidate_schema(rewritten.as_ref()) {
            self.statement_cache.clear();
            let statement = self
                .tx_ref()?
                .prepare(rewritten.as_ref())
                .await
                .map_err(map_pg_error)?;
            let (schema, _, _) = build_schema_and_decoders(statement.columns());
            return Ok(Statement::with_rewritten_sql(
                sql,
                rewritten.as_ref(),
                schema,
            ));
        }
        let cached = self.prepare_and_cache(rewritten.as_ref()).await?;
        Ok(Statement::with_rewritten_sql(
            sql,
            rewritten.as_ref(),
            Arc::clone(&cached.schema),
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
        self.execute_sql(stmt.effective_sql(), params).await
    }

    async fn query_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'t>>
    where
        't: 'p,
    {
        self.query_sql(stmt.effective_sql(), params).await
    }

    async fn savepoint<'t, 'p>(&'t mut self, name: &'p str) -> Result<()>
    where
        't: 'p,
    {
        validate_savepoint_name(name)?;
        self.tx_ref()?
            .batch_execute(&format!("SAVEPOINT {name}"))
            .await
            .map_err(map_pg_error)
    }

    async fn release_savepoint<'t, 'p>(&'t mut self, name: &'p str) -> Result<()>
    where
        't: 'p,
    {
        validate_savepoint_name(name)?;
        self.tx_ref()?
            .batch_execute(&format!("RELEASE SAVEPOINT {name}"))
            .await
            .map_err(map_pg_error)
    }

    async fn rollback_to_savepoint<'t, 'p>(&'t mut self, name: &'p str) -> Result<()>
    where
        't: 'p,
    {
        validate_savepoint_name(name)?;
        self.statement_cache.clear();
        self.tx_ref()?
            .batch_execute(&format!("ROLLBACK TO SAVEPOINT {name}"))
            .await
            .map_err(map_pg_error)
    }

    async fn commit(mut self) -> Result<()> {
        self.statement_cache.clear();
        let tx = self.take_tx()?;
        tx.commit().await.map_err(map_pg_error)?;
        self.finished = true;
        Ok(())
    }

    async fn rollback(mut self) -> Result<()> {
        self.statement_cache.clear();
        let tx = self.take_tx()?;
        tx.rollback().await.map_err(map_pg_error)?;
        self.finished = true;
        Ok(())
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(postgresql) = self.postgresql.take() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                drop(handle.spawn_blocking(move || drop(postgresql)));
            } else {
                drop(postgresql);
            }
        }
    }
}

impl Connection {
    #[expect(
        clippy::too_many_lines,
        reason = "embedded PostgreSQL bootstrap, error sanitization, and non-blocking teardown stay cohesive in one constructor"
    )]
    pub(crate) async fn new(url: &str, password: Option<String>) -> Result<Self> {
        let parsed_url = Url::parse(url)?;
        let embedded = parsed_url
            .query_pairs()
            .any(|(key, value)| key == "embedded" && value == "true");
        let tls_config = if embedded {
            TlsConfig::disabled()
        } else {
            TlsConfig::from_url(&parsed_url)?
        };
        let mut database_url = url.to_string();
        let mut embedded_password: Option<String> = None;

        let postgresql = if embedded {
            let settings = build_embedded_settings(&parsed_url, password)?;
            let settings_pw = settings.password.clone();
            embedded_password = Some(settings_pw.clone());

            let mut postgresql = PostgreSQL::new(settings);
            let setup_guard = POSTGRESQL_SETUP_MUTEX.lock().await;
            if let Err(error) = postgresql.setup().await {
                drop(setup_guard);
                drop(tokio::task::spawn_blocking(move || drop(postgresql)).await);
                return Err(Error::io(sanitize_embedded_error_with_secrets(
                    url,
                    None,
                    Some(&settings_pw),
                    &error,
                )));
            }
            drop(setup_guard);
            let version = postgresql.settings().version.clone();
            debug!("Starting embedded PostgreSQL {version} server");
            if let Err(error) = postgresql.start().await {
                drop(tokio::task::spawn_blocking(move || drop(postgresql)).await);
                return Err(Error::io(sanitize_embedded_error_with_secrets(
                    url,
                    None,
                    Some(&settings_pw),
                    &error,
                )));
            }

            let embedded_settings = postgresql.settings().clone();
            let bootstrap_res: Result<()> = async {
                let bootstrap_url = build_embedded_bootstrap_url(&embedded_settings)?;
                let bootstrap_client = connect_with_tls(&bootstrap_url, &TlsConfig::disabled())
                    .await
                    .map_err(|error| {
                        Error::connection(sanitize_embedded_error_with_secrets(
                            url,
                            Some(&bootstrap_url),
                            Some(&settings_pw),
                            &error,
                        ))
                    })?;
                if embedded_settings.username != "postgres" {
                    let quoted_role =
                        format!("\"{}\"", embedded_settings.username.replace('"', "\"\""));
                    let quoted_pw = format!("'{}'", embedded_settings.password.replace('\'', "''"));
                    let create_role_sql = format!(
                        "CREATE ROLE {quoted_role} WITH LOGIN SUPERUSER PASSWORD {quoted_pw}"
                    );
                    if let Err(err) = bootstrap_client.batch_execute(&create_role_sql).await
                        && err.code() != Some(&SqlState::DUPLICATE_OBJECT)
                    {
                        return Err(Error::io(sanitize_embedded_error_with_secrets(
                            url,
                            Some(&bootstrap_url),
                            Some(&settings_pw),
                            &err,
                        )));
                    }
                }
                let owner_clause = if embedded_settings.username == "postgres" {
                    String::new()
                } else {
                    format!(
                        " OWNER \"{}\"",
                        embedded_settings.username.replace('"', "\"\"")
                    )
                };
                let create_db_sql = format!("CREATE DATABASE \"embedded\"{owner_clause}");
                if let Err(err) = bootstrap_client.batch_execute(&create_db_sql).await
                    && err.code() != Some(&SqlState::DUPLICATE_DATABASE)
                {
                    return Err(Error::io(sanitize_embedded_error_with_secrets(
                        url,
                        Some(&bootstrap_url),
                        Some(&settings_pw),
                        &err,
                    )));
                }
                Ok(())
            }
            .await;
            if let Err(err) = bootstrap_res {
                stop_and_drop_embedded(postgresql).await;
                return Err(err);
            }
            match build_embedded_database_url(&embedded_settings, "embedded") {
                Ok(db_url) => database_url = db_url,
                Err(err) => {
                    stop_and_drop_embedded(postgresql).await;
                    return Err(err);
                }
            }
            Some(postgresql)
        } else {
            None
        };

        let client = match connect_with_tls(&database_url, &tls_config).await {
            Ok(client) => client,
            Err(error) => {
                if let Some(pg) = postgresql {
                    stop_and_drop_embedded(pg).await;
                }
                return Err(Error::connection(sanitize_embedded_error_with_secrets(
                    url,
                    Some(&database_url),
                    embedded_password.as_deref(),
                    &error,
                )));
            }
        };

        Ok(Self {
            url: url.to_string(),
            postgresql,
            client: Some(client),
            statement_cache: StatementCache::default(),
            dirty: false,
        })
    }

    fn client_ref(&self) -> Result<&Client> {
        self.client
            .as_ref()
            .ok_or_else(|| Error::connection("PostgreSQL connection is closed"))
    }

    #[cfg(test)]
    fn client_mut(&mut self) -> Result<&mut Client> {
        self.client
            .as_mut()
            .ok_or_else(|| Error::connection("PostgreSQL connection is closed"))
    }

    /// Starts a zero-boxing driver-native [`PgTransaction`] backed by `tokio_postgres::Transaction`.
    ///
    /// # Errors
    /// Returns an error if starting the transaction fails.
    pub async fn begin_transaction(&mut self) -> Result<PgTransaction<'_>> {
        let client = self
            .client
            .as_mut()
            .ok_or_else(|| Error::connection("PostgreSQL connection is closed"))?;
        let tx = client.transaction().await.map_err(map_pg_error)?;
        Ok(PgTransaction {
            tx: Some(tx),
            statement_cache: &mut self.statement_cache,
            dirty: &mut self.dirty,
            finished: false,
        })
    }

    /// Prepares `sql` and inserts it into `self.statement_cache`.
    ///
    /// Callers must only invoke this for statements where `may_invalidate_schema(sql)` is `false`,
    /// preserving the invariant that cache hits never require re-scanning for schema invalidation.
    async fn prepare_and_cache(&mut self, sql: &str) -> Result<Arc<CachedPgStatement>> {
        let statement = self
            .client_ref()?
            .prepare(sql)
            .await
            .map_err(map_pg_error)?;
        let (schema, decoders, has_extras) = build_schema_and_decoders(statement.columns());
        let cached = Arc::new(CachedPgStatement {
            statement,
            schema,
            decoders,
            has_extras,
        });
        self.statement_cache
            .insert(sql.to_string(), Arc::clone(&cached));
        Ok(cached)
    }

    async fn execute_sql(&mut self, sql: &str, params: &[ValueRef<'_>]) -> Result<u64> {
        if let Some(cached) = self.statement_cache.get(sql).cloned() {
            return match self
                .client_ref()?
                .execute_raw(&cached.statement, params.iter().copied().map(PgParam))
                .await
            {
                Ok(rows) => Ok(rows),
                Err(error) if is_cached_plan_invalid(&error) => {
                    let _ = self.statement_cache.remove(sql);
                    let fresh = self.prepare_and_cache(sql).await?;
                    self.client_ref()?
                        .execute_raw(&fresh.statement, params.iter().copied().map(PgParam))
                        .await
                        .map_err(map_pg_error)
                }
                Err(error) => Err(map_pg_error(error)),
            };
        }

        if may_invalidate_schema(sql) {
            self.statement_cache.clear();
            let statement = self
                .client_ref()?
                .prepare(sql)
                .await
                .map_err(map_pg_error)?;
            return self
                .client_ref()?
                .execute_raw(&statement, params.iter().copied().map(PgParam))
                .await
                .map_err(map_pg_error);
        }

        let cached = self.prepare_and_cache(sql).await?;
        self.client_ref()?
            .execute_raw(&cached.statement, params.iter().copied().map(PgParam))
            .await
            .map_err(map_pg_error)
    }

    async fn query_sql<'c>(
        &'c mut self,
        sql: &str,
        params: &[ValueRef<'_>],
    ) -> Result<PostgresQueryResult<'c>> {
        if let Some(cached) = self.statement_cache.get(sql).cloned() {
            let (active_cached, row_stream) = match self
                .client_ref()?
                .query_raw(&cached.statement, params.iter().copied().map(PgParam))
                .await
            {
                Ok(stream) => (cached, stream),
                Err(error) if is_cached_plan_invalid(&error) => {
                    let _ = self.statement_cache.remove(sql);
                    let fresh = self.prepare_and_cache(sql).await?;
                    let stream = self
                        .client_ref()?
                        .query_raw(&fresh.statement, params.iter().copied().map(PgParam))
                        .await
                        .map_err(map_pg_error)?;
                    (fresh, stream)
                }
                Err(error) => return Err(map_pg_error(error)),
            };
            return Ok(PostgresQueryResult::new(
                Arc::clone(&active_cached.schema),
                Arc::clone(&active_cached.decoders),
                active_cached.has_extras,
                row_stream,
            ));
        }

        if may_invalidate_schema(sql) {
            self.statement_cache.clear();
            let statement = self
                .client_ref()?
                .prepare(sql)
                .await
                .map_err(map_pg_error)?;
            let (schema, decoders, has_extras) = build_schema_and_decoders(statement.columns());
            let row_stream = self
                .client_ref()?
                .query_raw(&statement, params.iter().copied().map(PgParam))
                .await
                .map_err(map_pg_error)?;
            return Ok(PostgresQueryResult::new(
                schema, decoders, has_extras, row_stream,
            ));
        }

        let cached = self.prepare_and_cache(sql).await?;
        let row_stream = self
            .client_ref()?
            .query_raw(&cached.statement, params.iter().copied().map(PgParam))
            .await
            .map_err(map_pg_error)?;
        Ok(PostgresQueryResult::new(
            Arc::clone(&cached.schema),
            Arc::clone(&cached.decoders),
            cached.has_extras,
            row_stream,
        ))
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = PostgresQueryResult<'c>;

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
        self.execute_sql(rewritten.as_ref(), params).await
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
        self.query_sql(rewritten.as_ref(), params).await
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
        if may_invalidate_schema(rewritten.as_ref()) {
            self.statement_cache.clear();
            let statement = self
                .client_ref()?
                .prepare(rewritten.as_ref())
                .await
                .map_err(map_pg_error)?;
            let (schema, _, _) = build_schema_and_decoders(statement.columns());
            return Ok(Statement::with_rewritten_sql(
                sql,
                rewritten.as_ref(),
                schema,
            ));
        }
        let cached = self.prepare_and_cache(rewritten.as_ref()).await?;
        Ok(Statement::with_rewritten_sql(
            sql,
            rewritten.as_ref(),
            Arc::clone(&cached.schema),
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
        self.execute_sql(stmt.effective_sql(), params).await
    }

    async fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        self.query_sql(stmt.effective_sql(), params).await
    }

    async fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> Result<u64>
    where
        'c: 'p,
    {
        self.statement_cache.clear();
        self.client_ref()?
            .batch_execute(sql)
            .await
            .map_err(map_pg_error)?;
        Ok(0)
    }

    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        Box::pin(async move {
            let tx = self.begin_transaction().await?;
            Ok(Box::new(DynTransaction::new(tx)) as Box<dyn Transaction + 'c>)
        })
    }

    fn is_dirty(&self) -> bool {
        self.dirty || self.client.as_ref().is_none_or(Client::is_closed)
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    async fn reset(&mut self) -> Result<()> {
        self.statement_cache.clear();
        let client = self.client_ref()?;
        if client.is_closed() {
            return Err(Error::connection("PostgreSQL connection is closed"));
        }
        if let Err(error) = client.batch_execute("ROLLBACK").await
            && error.code() != Some(&SqlState::NO_ACTIVE_SQL_TRANSACTION)
        {
            return Err(map_pg_error(error));
        }
        client.check_connection().await.map_err(map_pg_error)?;
        self.dirty = false;
        Ok(())
    }

    async fn close(&mut self) -> Result<()> {
        self.statement_cache.clear();
        drop(self.client.take());
        if let Some(postgresql) = self.postgresql.take() {
            let stop_res = if postgresql.status() == Status::Started {
                postgresql.stop().await
            } else {
                Ok(())
            };
            drop(tokio::task::spawn_blocking(move || drop(postgresql)).await);
            if let Err(error) = stop_res {
                return Err(Error::io(sanitize_embedded_error(&self.url, &error)));
            }
        }

        Ok(())
    }

    async fn is_healthy(&mut self) -> bool {
        let Some(client) = &self.client else {
            return false;
        };
        client.check_connection().await.is_ok()
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = rsql_driver_postgresql::get_metadata(&mut DynConnectionRef(self)).await?;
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

fn is_cached_plan_invalid(error: &tokio_postgres::Error) -> bool {
    error.as_db_error().is_some_and(|db_err| {
        db_err.code().code() == "0A000"
            && db_err
                .message()
                .contains("cached plan must not change result type")
    })
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used directly with Result::map_err"
)]
pub(crate) fn map_pg_error(error: tokio_postgres::Error) -> Error {
    if let Some(db_err) = error.as_db_error() {
        let code = db_err.code().code().to_string();
        let retryable = matches!(code.as_str(), "40001" | "40P01" | "55P03");
        Error::query_with_state(db_err.message().to_string(), Some(code), retryable)
    } else if error.is_closed() {
        Error::connection(error.to_string())
    } else {
        Error::io(error.to_string())
    }
}

// postgresql_embedded does not publish a PostgreSQL asset for Windows ARM.
#[cfg(all(test, not(all(target_os = "windows", target_arch = "aarch64"))))]
mod test {
    use crate::Driver;
    use jiff::Timestamp;
    use jiff::civil::{Date, DateTime, Time};
    use rsql_driver::{
        ConnectionExt, Driver as _, ErrorKind, QueryResult, QueryResultExt, Result, Row, Value,
    };
    use serde_json::json;
    use std::str::FromStr;

    const DATABASE_URL: &str = "postgres://?embedded=true";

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

        let timestamps =
            test_data_type("SELECT ARRAY[NULL, TIMESTAMPTZ '2024-01-02 03:04:05+00']").await?;
        assert!(
            matches!(timestamps, Some(Value::Array(items)) if matches!(items.as_slice(), [Value::Null, Value::DateTime(_)]))
        );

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

        let result = test_data_type("SELECT ARRAY[1.23, 4.56]::DECIMAL(10,2)[]").await?;
        assert_eq!(
            result,
            Some(Value::Array(vec![
                Value::Decimal(rust_decimal::Decimal::from_str("1.23").expect("invalid decimal")),
                Value::Decimal(rust_decimal::Decimal::from_str("4.56").expect("invalid decimal")),
            ]))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_date() -> Result<()> {
        let result = test_data_type("SELECT CAST('1983-01-01' as date)").await?;
        let value = result.expect("value is None");
        let date = Date::new(1983, 1, 1)?;
        assert_eq!(value, Value::Date(date));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_time() -> Result<()> {
        let result = test_data_type("SELECT CAST('1:23:45' as time)").await?;
        let value = result.expect("value is None");
        let time = Time::new(1, 23, 45, 0)?;
        assert_eq!(value, Value::Time(time));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_date_time() -> Result<()> {
        let result = test_data_type("SELECT CAST('1983-01-01 1:23:45' as timestamp)").await?;
        let value = result.expect("value is None");
        let date = Date::new(1983, 1, 1)?;
        let time = Time::new(1, 23, 45, 0)?;
        let date_time = DateTime::from_parts(date, time);
        assert_eq!(value, Value::DateTime(date_time));

        let now = jiff::tz::Offset::UTC.to_datetime(Timestamp::now());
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

        let mut param_qr = connection
            .query("SELECT ?::INT4, ?::TEXT", (7i32, "ok"))
            .await?;
        let row = param_qr.next().await?.expect("row");
        assert_eq!(
            row.to_owned_values()?,
            vec![Value::I32(7), Value::String("ok".to_string())]
        );
        assert!(param_qr.next().await?.is_none());
        drop(param_qr);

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
    #[expect(
        clippy::big_endian_bytes,
        reason = "PostgreSQL binary parameters use network byte order"
    )]
    fn test_pg_param_numeric_conversions() {
        use super::*;

        let values = [
            ValueRef::I8(42),
            ValueRef::I16(42),
            ValueRef::I32(42),
            ValueRef::I64(42),
            ValueRef::U8(42),
            ValueRef::U16(42),
        ];
        for value in values {
            for (ty, expected) in [
                (Type::INT2, &42i16.to_be_bytes()[..]),
                (Type::INT4, &42i32.to_be_bytes()[..]),
                (Type::INT8, &42i64.to_be_bytes()[..]),
            ] {
                let mut buf = BytesMut::new();
                assert!(matches!(
                    PgParam(value).to_sql_checked(&ty, &mut buf),
                    Ok(IsNull::No)
                ));
                assert_eq!(buf.as_ref(), expected, "{value:?} as {ty}");
            }
        }
        let mut buf = BytesMut::new();
        assert!(matches!(
            PgParam(ValueRef::F32(1.5)).to_sql_checked(&Type::FLOAT8, &mut buf),
            Ok(IsNull::No)
        ));
        assert_eq!(buf.as_ref(), &1.5f64.to_be_bytes());

        for (value, ty) in [
            (ValueRef::I32(i32::MAX), Type::INT2),
            (ValueRef::I64(i64::MIN), Type::INT4),
            (ValueRef::U16(u16::MAX), Type::INT2),
            (ValueRef::U32(u32::MAX), Type::INT4),
        ] {
            let mut out = BytesMut::new();
            assert!(PgParam(value).to_sql_checked(&ty, &mut out).is_err());
            assert_eq!(out.len(), 0);
        }
    }

    #[test]
    fn test_pg_param_json_and_timestamps() {
        use super::*;

        let items = [Value::I32(1)];
        let epoch = Timestamp::UNIX_EPOCH;
        let mut buf = BytesMut::new();
        for (value, ty, expected) in [
            (ValueRef::Str("[1]"), Type::JSON, &b"[1]"[..]),
            (ValueRef::Array(&items), Type::JSONB, &b"\x01[1]"[..]),
            (
                ValueRef::Timestamp(epoch),
                Type::TEXT,
                &b"1970-01-01T00:00:00Z"[..],
            ),
        ] {
            buf.clear();
            assert!(matches!(
                PgParam(value).to_sql_checked(&ty, &mut buf),
                Ok(IsNull::No)
            ));
            assert_eq!(buf.as_ref(), expected);
        }
        let dt = jiff::tz::Offset::UTC.to_datetime(epoch);
        let mut timestamp = BytesMut::new();
        let mut timestamptz = BytesMut::new();
        assert!(
            PgParam(ValueRef::Timestamp(epoch))
                .to_sql_checked(&Type::TIMESTAMP, &mut timestamp)
                .is_ok()
        );
        assert!(
            PgParam(ValueRef::DateTime(dt))
                .to_sql_checked(&Type::TIMESTAMPTZ, &mut timestamptz)
                .is_ok()
        );
        assert_eq!(timestamp.len(), 8);
        assert_eq!(timestamp, timestamptz);
    }

    #[tokio::test]
    async fn test_transaction_prepare_cache_and_schema_changing_query() -> Result<()> {
        use super::*;
        use rsql_driver::TypedTransactionExt;

        let mut conn = TypedDriver::connect(&Driver, DATABASE_URL).await?;
        let mut tx = conn.begin_transaction().await?;
        let sql = "SELECT ?::int AS id";
        let first = tx.prepare(sql).await?;
        let second = tx.prepare(sql).await?;
        assert!(Arc::ptr_eq(first.schema(), second.schema()));
        assert_eq!(second.effective_sql(), "SELECT $1::int AS id");

        let ddl = tx
            .prepare("CREATE TEMP TABLE prepared_ddl (id INT)")
            .await?;
        assert!(ddl.schema().is_empty());
        let mut result = tx.query_prepared(&ddl, ()).await?;
        assert!(result.next().await?.is_none());
        drop(result);
        let after = tx.prepare(sql).await?;
        assert!(!Arc::ptr_eq(first.schema(), after.schema()));
        let row: (i64,) = tx
            .query_one_as("SELECT count(*) FROM prepared_ddl", ())
            .await?;
        assert_eq!(row, (0,));
        tx.rollback().await?;
        Ok(())
    }

    #[test]
    fn test_driver_identifier_and_pg_param_all_variants() {
        use super::*;
        use rsql_driver::Driver as DynDriverTrait;

        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "postgres");
        assert_eq!(DynDriverTrait::identifier(&driver), "postgres");
        assert_eq!(format!("{driver:?}"), "Driver");
        assert!(PgParam::accepts(&Type::INT4));

        let bytes = [1u8, 2, 3];
        let arr = [Value::I32(1)];
        let json_map = Value::from(json!({"k": 1}));
        let cases: &[(ValueRef<'_>, Type)] = &[
            (ValueRef::Null, Type::TEXT),
            (ValueRef::Bool(true), Type::BOOL),
            (ValueRef::I8(-8), Type::INT2),
            (ValueRef::I16(-16), Type::INT2),
            (ValueRef::I32(-32), Type::INT4),
            (ValueRef::I64(-64), Type::INT8),
            (ValueRef::I128(-128), Type::TEXT),
            (ValueRef::U8(8), Type::INT2),
            (ValueRef::U16(16), Type::INT4),
            (ValueRef::U32(32), Type::OID),
            (ValueRef::U64(64), Type::INT8),
            (ValueRef::U128(128), Type::TEXT),
            (ValueRef::F32(1.5), Type::FLOAT4),
            (ValueRef::F64(2.5), Type::FLOAT8),
            (ValueRef::Str("hello"), Type::TEXT),
            (ValueRef::Json(r#"{"k":1}"#), Type::JSON),
            (ValueRef::Json(r#"{"k":1}"#), Type::JSONB),
            (ValueRef::Json(r#"{"k":1}"#), Type::TEXT),
            (ValueRef::Bytes(&bytes), Type::BYTEA),
            (
                ValueRef::Decimal(rust_decimal::Decimal::new(1234, 2)),
                Type::NUMERIC,
            ),
            (ValueRef::Date(Date::constant(2024, 6, 15)), Type::DATE),
            (ValueRef::Time(Time::constant(12, 34, 56, 0)), Type::TIME),
            (
                ValueRef::DateTime(DateTime::constant(2024, 6, 15, 12, 34, 56, 0)),
                Type::TIMESTAMP,
            ),
            (ValueRef::Uuid(uuid::Uuid::nil()), Type::UUID),
            (ValueRef::Array(&arr), Type::TEXT),
            (json_map.as_ref(), Type::TEXT),
        ];

        for (val, ty) in cases {
            let mut buf = BytesMut::new();
            let res = PgParam(*val).to_sql_checked(ty, &mut buf);
            let is_null = res.expect("encode PostgreSQL value");
            assert_eq!(
                matches!(is_null, IsNull::Yes),
                val.is_null(),
                "{val:?} as {ty}"
            );
        }
        let mut overflow_buf = BytesMut::new();
        assert!(
            PgParam(ValueRef::U64(u64::MAX))
                .to_sql_checked(&Type::INT8, &mut overflow_buf)
                .is_err()
        );
    }

    #[tokio::test]
    async fn test_connect_errors() {
        use super::*;
        use rsql_driver::Driver as DynDriverTrait;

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
            Connection::new("postgres://postgres@127.0.0.1:1/db", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::Connection(_))
        ));
    }

    #[tokio::test]
    async fn test_prepared_dialect_and_errors() -> Result<()> {
        use super::*;
        use sqlparser::parser::Parser;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        assert!(format!("{conn:?}").contains("Connection"));
        assert!(conn.is_healthy().await);

        let _ = conn
            .execute_batch("CREATE TABLE p_test (id INT4 PRIMARY KEY, label TEXT);")
            .await?;

        let ins = conn
            .prepare("INSERT INTO p_test (id, label) VALUES (?, ?)")
            .await?;
        let ins2 = conn
            .prepare("INSERT INTO p_test (id, label) VALUES (?, ?)")
            .await?;
        assert_eq!(ins.effective_sql(), ins2.effective_sql());
        let affected = conn
            .execute_prepared_refs(&ins, &[ValueRef::I32(1), ValueRef::Str("one")])
            .await?;
        assert_eq!(affected, 1);

        let dialect = conn.dialect();
        for (sql, expected) in [
            ("SELECT 1", StatementMetadata::Query),
            (
                "INSERT INTO p_test VALUES (2, 'two')",
                StatementMetadata::DML,
            ),
            ("CREATE TABLE t2 (id INT)", StatementMetadata::DDL),
            (
                "CREATE EXTENSION IF NOT EXISTS pgcrypto",
                StatementMetadata::DDL,
            ),
            (
                "CREATE FUNCTION f() RETURNS INT LANGUAGE SQL AS 'SELECT 1'",
                StatementMetadata::DDL,
            ),
            ("SHOW ALL", StatementMetadata::Query),
            ("SET search_path TO public", StatementMetadata::Unknown),
        ] {
            let stmts = Parser::parse_sql(dialect.as_ref(), sql).unwrap_or_default();
            let stmt = stmts.first().expect("expected stmt");
            assert_eq!(conn.match_statement(stmt), expected, "sql: {sql}");
        }

        let mut div_qr = conn
            .query_refs("SELECT 1 / (g - 2) FROM generate_series(1, 5) g", &[])
            .await?;
        let error = loop {
            match div_qr.next().await {
                Ok(row) => assert!(row.is_some(), "expected division error before EOF"),
                Err(err) => break err,
            }
        };
        assert_eq!(error.sqlstate(), Some("22012"));
        drop(div_qr);

        assert!(conn.prepare("SELECT FROM").await.is_err());
        assert!(conn.execute_batch("INVALID SQL").await.is_err());

        conn.close().await?;
        assert!(!conn.is_healthy().await);
        assert!(conn.reset().await.is_err());
        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_extended_types_nulls_extras_and_unsupported() -> Result<()> {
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
                ARRAY['{"a":1}'::json, '{"b":2}'::json],
                ARRAY['{"a":1}'::jsonb],
                ARRAY['\x0102'::bytea],
                ARRAY['2024-01-01'::date],
                ARRAY['01:02:03'::time],
                ARRAY['2024-01-01 01:02:03'::timestamp],
                ARRAY[now()],
                NULL::bit(3),
                NULL::json,
                NULL::"char",
                NULL::timestamptz,
                NULL::timestamptz[],
                NULL::int4[],
                NULL::text,
                NULL::bytea
        "#;
        let mut qr = conn.query_refs(sql, &[]).await?;
        assert!(format!("{qr:?}").contains("PostgresQueryResult"));
        assert!(qr.current_row().is_none());
        let row = qr.next().await?.expect("expected row");
        assert_eq!(row.schema().len(), 21);
        assert_eq!(row.len(), 21);
        for idx in 0..13 {
            assert!(!row.get_ref(idx)?.is_null(), "col {idx} should not be null");
        }
        for idx in 13..21 {
            assert_eq!(
                row.get_ref(idx)?,
                ValueRef::Null,
                "col {idx} should be null"
            );
        }
        assert!(row.get_ref(99).is_err());
        assert!(qr.next().await?.is_none());
        assert!(qr.next().await?.is_none());
        drop(qr);

        let mut extra_qr = conn
            .query_refs(
                "SELECT B'10'::bit(2), '{\"k\":1}'::json, 'X'::\"char\" FROM generate_series(1, 2)",
                &[],
            )
            .await?;
        let mut extra_rows = 0usize;
        while let Some(row) = extra_qr.next().await? {
            assert_eq!(row.get_ref(0)?, ValueRef::Str("10"));
            assert!(!row.get_ref(1)?.is_null());
            assert_eq!(row.get_ref(2)?, ValueRef::Str("X"));
            extra_rows += 1;
        }
        assert_eq!(extra_rows, 2);
        drop(extra_qr);

        let mut xml_qr = conn.query_refs("SELECT '<a>b</a>'::xml AS x", &[]).await?;
        let row = xml_qr.next().await?.expect("expected row");
        assert!(matches!(
            row.get_ref(0).map_err(Error::into_kind),
            Err(ErrorKind::UnsupportedColumnType { .. })
        ));
        drop(xml_qr);

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_timetz_json_binding_and_ddl_invalidation() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;

        let _ = conn
            .execute_batch("CREATE TABLE json_ddl (id INT4, doc JSON, docb JSONB);")
            .await?;
        let raw_json = r#"{"ok":true}"#;
        let _ = conn
            .execute_refs(
                "INSERT INTO json_ddl (id, doc, docb) VALUES (?, ?, ?)",
                &[
                    ValueRef::I32(1),
                    ValueRef::Json(raw_json),
                    ValueRef::Json(raw_json),
                ],
            )
            .await?;
        let mut jqr = conn
            .query_refs(
                "SELECT doc, docb, '01:02:03+02'::timetz, ARRAY['04:05:06-05'::timetz], NULL::int4[] FROM json_ddl",
                &[],
            )
            .await?;
        let jrow = jqr.next().await?.expect("json row");
        assert!(!jrow.is_null(0)?);
        assert!(jrow.is_null(4)?);
        assert_eq!(jrow.get_ref(2)?, ValueRef::Str("01:02:03+02:00"));
        assert_eq!(
            jrow.get_ref(3)?.into_owned(),
            Value::Array(vec![Value::String("04:05:06-05:00".to_string())])
        );
        drop(jqr);

        let _cached_sel = conn.prepare("SELECT * FROM json_ddl").await?;
        let _ = conn
            .execute_refs(
                "ALTER TABLE json_ddl ADD COLUMN extra TEXT DEFAULT 'hi'",
                &[],
            )
            .await?;
        let mut after_ddl = conn.query_refs("SELECT * FROM json_ddl", &[]).await?;
        assert_eq!(after_ddl.schema().len(), 4);
        let drow = after_ddl.next().await?.expect("row after ddl");
        assert_eq!(drow.get_ref(3)?, ValueRef::Str("hi"));
        drop(after_ddl);

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_typed_row_getters_extras_cache_and_cached_plan_retry() -> Result<()> {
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
                NULL::bytea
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

        let typed = rsql_driver::TypedQueryResult::current_typed_row(&qr).expect("typed row");
        assert_eq!(
            crate::results::decode_extra_value(typed.raw_row(), 0, PgColKind::Int4)?,
            None
        );
        assert!(crate::results::decode_opt::<i32>(typed.raw_row(), 7).is_err());
        assert!(typed.get_or_decode_extra(99, PgColKind::Bit).is_err());
        drop(qr);

        assert_pg_replace_row_extras(&conn).await;

        conn.close().await?;
        Ok(())
    }

    #[expect(
        clippy::expect_used,
        reason = "test helper asserts embedded PostgreSQL query succeeds"
    )]
    async fn assert_pg_replace_row_extras(conn: &super::Connection) {
        use super::*;
        let client = conn.client.as_ref().expect("connected client");
        let first_raw = client
            .query_one("SELECT 1::int4", &[])
            .await
            .expect("first raw");
        let second_raw = client
            .query_one("SELECT B'10'::bit(2)", &[])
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

    #[tokio::test]
    async fn test_cached_plan_invalidation_retry() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        // Parameter errors must propagate without retrying or evicting a valid plan.
        let sql = "SELECT $1::int4";
        let _ = conn.prepare_and_cache(sql).await?;
        assert!(conn.execute_sql(sql, &[]).await.is_err());
        assert!(conn.query_sql(sql, &[]).await.is_err());
        assert!(conn.statement_cache.get(sql).is_some());

        assert!(conn.execute_refs("CREATE TABLE (bad", &[]).await.is_err());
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
        let _ = conn
            .execute_batch(
                "CREATE TABLE plan_inv (id INT4, v INT4);
                 INSERT INTO plan_inv VALUES (1, 10);
                 CREATE FUNCTION bump_plan_inv() RETURNS INT4 LANGUAGE plpgsql AS $$
                 BEGIN
                     EXECUTE 'ALTER TABLE plan_inv ALTER COLUMN v TYPE TEXT USING v::text';
                     RETURN 1;
                 END;
                 $$;",
            )
            .await?;
        let mut q1 = conn
            .query_refs(
                "SELECT id, v FROM plan_inv WHERE id = ?",
                &[ValueRef::I32(1)],
            )
            .await?;
        assert!(q1.next().await?.is_some());
        drop(q1);
        let _ = conn
            .execute_refs(
                "UPDATE plan_inv SET id = id WHERE id = ? RETURNING v",
                &[ValueRef::I32(1)],
            )
            .await?;
        let mut alt = conn.query_refs("SELECT bump_plan_inv()", &[]).await?;
        assert!(alt.next().await?.is_some());
        drop(alt);
        let mut q2 = conn
            .query_refs(
                "SELECT id, v FROM plan_inv WHERE id = ?",
                &[ValueRef::I32(1)],
            )
            .await?;
        let r2 = q2.next().await?.expect("re-prepared row");
        assert_eq!(r2.get_str(1)?, Some("10"));
        drop(q2);
        let updated = conn
            .execute_refs(
                "UPDATE plan_inv SET id = id WHERE id = ? RETURNING v",
                &[ValueRef::I32(1)],
            )
            .await?;
        assert_eq!(updated, 1);

        // Runtime errors on DDL, DML execute_raw, and query_raw
        assert!(
            conn.execute_refs("DROP TABLE nonexistent_pg_table_xyz", &[])
                .await
                .is_err()
        );
        assert!(
            conn.execute_refs(
                "INSERT INTO plan_inv VALUES (1 / ?, 'x')",
                &[ValueRef::I32(0)]
            )
            .await
            .is_err()
        );
        assert!(
            conn.query_refs("SELECT 1 / ?", &[ValueRef::I32(0)])
                .await
                .is_err()
        );

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_typed_null_json_array_timestamp_and_jsonb_ops() -> Result<()> {
        use super::*;
        use rsql_driver::{RawJson, TypedConnectionExt};

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;

        let _ = conn
            .execute_batch(
                "CREATE TABLE pg_param_matrix (
                    id INT4 PRIMARY KEY,
                    i8_col INT8,
                    b_col BOOL,
                    ts_col TIMESTAMPTZ,
                    j_col JSON,
                    jb_col JSONB,
                    i4_arr INT4[],
                    txt_arr TEXT[],
                    ts_arr TIMESTAMPTZ[]
                );",
            )
            .await?;

        // 1. Typed NULLs + empty typed array.
        let empty_arr: Vec<Value> = Vec::new();
        let _ = conn
            .execute(
                "INSERT INTO pg_param_matrix VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    1u32,
                    Option::<i64>::None,
                    Option::<bool>::None,
                    Option::<Timestamp>::None,
                    Option::<&str>::None,
                    Option::<&str>::None,
                    &empty_arr,
                    Option::<&[Value]>::None,
                    Option::<&[Value]>::None,
                ),
            )
            .await?;

        // 2. Timezone-aware ZonedDateTime, RawJson, Map, Arrays with NULLs, TIMESTAMPTZ[].
        let instant: Timestamp = "2025-06-15T10:00:00Z".parse()?;
        let zoned = instant.to_zoned_datetime(jiff::tz::TimeZone::fixed(jiff::tz::offset(-4)));
        let map_val = Value::from(json!({"role": "admin", "level": 3}));
        let i4_arr = vec![Value::I32(10), Value::Null, Value::I32(30)];
        let txt_arr = vec![
            Value::String("x".to_string()),
            Value::String("y".to_string()),
        ];
        let ts_arr = vec![Value::Timestamp(instant)];
        let _ = conn
            .execute(
                "INSERT INTO pg_param_matrix VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                (
                    2u32,
                    99u32,
                    true,
                    &zoned,
                    RawJson(r#"{"kind":"raw"}"#),
                    &map_val,
                    &i4_arr,
                    &txt_arr,
                    &ts_arr,
                ),
            )
            .await?;

        let filter_ids = vec![Value::I32(1), Value::I32(2)];
        let mut qr = conn
            .query(
                "SELECT id, i8_col, EXTRACT(EPOCH FROM ts_col)::INT8, i4_arr, txt_arr FROM pg_param_matrix WHERE id = ANY(?) ORDER BY id",
                (&filter_ids,),
            )
            .await?;
        let r1 = qr.next().await?.expect("row 1");
        assert_eq!(r1.get_ref(0)?, ValueRef::I32(1));
        assert!(r1.is_null(1)?);
        assert_eq!(r1.get_ref(3)?.into_owned(), Value::Array(Vec::new()));
        let r2 = qr.next().await?.expect("row 2");
        assert_eq!(r2.get_ref(0)?, ValueRef::I32(2));
        assert_eq!(r2.get_ref(1)?, ValueRef::I64(99));
        assert_eq!(r2.get_ref(2)?, ValueRef::I64(instant.as_second()));
        assert_eq!(r2.get_ref(3)?.into_owned(), Value::Array(i4_arr));
        assert_eq!(r2.get_ref(4)?.into_owned(), Value::Array(txt_arr));
        drop(qr);

        // 3. Real PostgreSQL JSONB ?, ?|, ?&, ??, comments, and dollar quotes with ? params.
        let keys_all = vec![
            Value::String("role".to_string()),
            Value::String("level".to_string()),
        ];
        let mut jqr = conn
            .query(
                "SELECT id, $tag$keep ? me$tag$ FROM pg_param_matrix WHERE jb_col ? 'role' AND jb_col ?? ? AND jb_col ?& ? AND id = ?",
                ("level", &keys_all, 2i32),
            )
            .await?;
        let jrow = jqr.next().await?.expect("jsonb match row");
        assert_eq!(jrow.get_ref(0)?, ValueRef::I32(2));
        assert_eq!(jrow.get_ref(1)?, ValueRef::Str("keep ? me"));
        drop(jqr);

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_native_transaction_drop_rollback_and_aborted_recovery() -> Result<()> {
        use super::*;
        use rsql_driver::{TransactionExt, TypedConnectionExt, TypedTransactionExt};

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let _ = conn
            .execute("CREATE TABLE pg_tx (id INT4 PRIMARY KEY, name TEXT)", ())
            .await?;

        // Commit + savepoint via TypedTransaction
        let mut tx = conn.begin_transaction().await?;
        assert!(format!("{tx:?}").contains("PgTransaction"));
        let stmt = tx
            .prepare("INSERT INTO pg_tx (id, name) VALUES (?, ?)")
            .await?;
        assert_eq!(tx.execute_prepared(&stmt, (1i32, "committed")).await?, 1);
        let sel_stmt = tx.prepare("SELECT name FROM pg_tx WHERE id = ?").await?;
        let mut pqr = tx.query_prepared(&sel_stmt, (1i32,)).await?;
        assert_eq!(
            pqr.next().await?.expect("row").get_str(0)?,
            Some("committed")
        );
        drop(pqr);
        // DDL inside transaction clears statement cache and runs uncached
        let _ = tx
            .execute("CREATE TEMP TABLE pg_tx_ddl (x INT4)", ())
            .await?;
        let _ = tx.execute("DROP TABLE pg_tx_ddl", ()).await?;
        tx.savepoint("sp1").await?;
        let _ = tx
            .execute("INSERT INTO pg_tx (id, name) VALUES (?, ?)", (2i32, "sp"))
            .await?;
        tx.rollback_to_savepoint("sp1").await?;
        tx.release_savepoint("sp1").await?;
        let count: (i64,) = tx.query_one_as("SELECT COUNT(*) FROM pg_tx", ()).await?;
        assert_eq!(count, (1,));
        // Exercise invalid savepoint validation error paths
        assert!(tx.savepoint("").await.is_err());
        assert!(tx.rollback_to_savepoint("").await.is_err());
        assert!(tx.release_savepoint("").await.is_err());
        tx.commit().await?;
        assert!(!conn.is_dirty());

        // Exercise cached-plan invalidation retry and savepoint error paths inside PgTransaction
        exercise_pg_tx_plan_retry_and_savepoint_errors(&mut conn).await?;

        // Explicit mark_dirty + reset on clean connection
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

        // Drop uncommitted transaction -> dirty -> reset confirms rollback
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
        assert!(
            tx.execute("INSERT INTO pg_tx (id, name) VALUES (?, ?)", (1i32, "dup"))
                .await
                .is_err()
        );
        drop(tx);
        assert!(conn.is_dirty());
        conn.reset().await?;
        assert!(!conn.is_dirty());

        let rows: Vec<(i32, String)> = conn
            .query_as("SELECT id, name FROM pg_tx ORDER BY id", ())
            .await?;
        assert_eq!(rows, vec![(1, "committed".to_string())]);

        // Cancelling commit() or rollback() mid-await marks the connection dirty so reset() runs
        let tx = conn.begin_transaction().await?;
        poll_once_pending(tx.commit());
        assert!(conn.is_dirty());
        conn.reset().await?;
        assert!(!conn.is_dirty());

        let tx = conn.begin_transaction().await?;
        poll_once_pending(tx.rollback());
        assert!(conn.is_dirty());
        conn.reset().await?;
        assert!(!conn.is_dirty());

        conn.close().await?;
        assert!(conn.reset().await.is_err());
        Ok(())
    }

    fn poll_once_pending<F: Future>(fut: F) {
        let mut fut = std::pin::pin!(fut);
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
    }

    async fn exercise_pg_tx_plan_retry_and_savepoint_errors(
        conn: &mut super::Connection,
    ) -> Result<()> {
        exercise_pg_tx_savepoint_errors(conn).await?;
        exercise_pg_tx_plan_retry(conn).await
    }

    async fn exercise_pg_tx_savepoint_errors(conn: &mut super::Connection) -> Result<()> {
        use rsql_driver::{TypedTransaction, TypedTransactionExt};

        let mut tx_sp1 = conn.begin_transaction().await?;
        assert!(tx_sp1.rollback_to_savepoint("missing_sp").await.is_err());
        tx_sp1.rollback().await?;

        let mut tx_sp2 = conn.begin_transaction().await?;
        assert!(tx_sp2.release_savepoint("missing_sp").await.is_err());
        assert!(tx_sp2.savepoint("sp_aborted").await.is_err());
        tx_sp2.rollback().await?;

        let mut tx_ddl_err = conn.begin_transaction().await?;
        assert!(
            tx_ddl_err
                .execute("DROP TABLE no_such_pg_tx_table", ())
                .await
                .is_err()
        );
        tx_ddl_err.rollback().await?;
        Ok(())
    }

    async fn exercise_pg_tx_plan_retry(conn: &mut super::Connection) -> Result<()> {
        use super::*;
        use rsql_driver::{TypedConnectionExt, TypedTransactionExt};

        let _ = conn
            .execute("CREATE TABLE pg_tx_plan (id INT4, label TEXT)", ())
            .await?;
        let _ = conn
            .execute("INSERT INTO pg_tx_plan VALUES (1, 'a')", ())
            .await?;
        // Pre-populate statement_cache, then alter schema via raw client so the next
        // transaction hits SQLSTATE 0A000 (invalid cached plan) and evicts the stale entry.
        let _ = conn
            .prepare("SELECT * FROM pg_tx_plan WHERE id = ?")
            .await?;
        let _ = conn
            .prepare("UPDATE pg_tx_plan SET label = ? WHERE id = ? RETURNING *")
            .await?;
        conn.client_mut()?
            .batch_execute("ALTER TABLE pg_tx_plan ADD COLUMN extra INT4 DEFAULT 0")
            .await
            .map_err(map_pg_error)?;

        let mut tx_q = conn.begin_transaction().await?;
        // Inside an explicit PG transaction, 0A000 triggers cache eviction (PG aborts tx)
        assert!(
            tx_q.query("SELECT * FROM pg_tx_plan WHERE id = ?", (1i32,))
                .await
                .is_err()
        );
        tx_q.rollback().await?;

        // Re-populate UPDATE cache after rollback cleared statement_cache, then alter again to
        // exercise the 0A000 eviction path in PgTransaction::execute_sql as well.
        let _ = conn
            .prepare("UPDATE pg_tx_plan SET label = ? WHERE id = ? RETURNING *")
            .await?;
        conn.client_mut()?
            .batch_execute("ALTER TABLE pg_tx_plan ADD COLUMN extra2 INT4 DEFAULT 0")
            .await
            .map_err(map_pg_error)?;

        let mut tx_e = conn.begin_transaction().await?;
        assert!(
            tx_e.execute(
                "UPDATE pg_tx_plan SET label = ? WHERE id = ? RETURNING *",
                ("b", 1i32),
            )
            .await
            .is_err()
        );
        tx_e.rollback().await?;

        // Next transaction succeeds cleanly with refreshed 4-column cached plan
        let mut tx_ok = conn.begin_transaction().await?;
        let refreshed = tx_ok
            .query("SELECT * FROM pg_tx_plan WHERE id = ?", (1i32,))
            .await?;
        assert_eq!(refreshed.schema().len(), 4);
        drop(refreshed);
        assert!(tx_ok.query("SELECT 1 / 0", ()).await.is_err());
        tx_ok.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_rollback_cache_invalidation() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let _ = conn
            .execute_batch(
                "CREATE TABLE rb_t (id INT4, label TEXT);
                 INSERT INTO rb_t VALUES (1, 'base');",
            )
            .await?;

        // 1. Transactional ALTER TABLE + ROLLBACK invalidates cached 3-col plan.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn
            .execute_refs("ALTER TABLE rb_t ADD COLUMN extra TEXT DEFAULT 'tmp'", &[])
            .await?;
        let mut in_tx = conn.query_refs("SELECT * FROM rb_t", &[]).await?;
        assert_eq!(in_tx.schema().len(), 3);
        let _ = in_tx.next().await?;
        drop(in_tx);
        let _ = conn.execute_refs("ROLLBACK", &[]).await?;

        let mut after_rb = conn.query_refs("SELECT * FROM rb_t", &[]).await?;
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

        // 2. Rolled-back TEMP table shadowing base table of identical shape invalidates cached OID.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn
            .execute_refs("CREATE TEMP TABLE rb_t (id INT4, label TEXT)", &[])
            .await?;
        let _ = conn
            .execute_refs("INSERT INTO rb_t VALUES (2, 'temp')", &[])
            .await?;
        let mut temp_qr = conn.query_refs("SELECT id, label FROM rb_t", &[]).await?;
        let temp_row = temp_qr.next().await?.expect("temp row");
        assert_eq!(temp_row.get_ref(1)?, ValueRef::Str("temp"));
        drop(temp_qr);
        let _ = conn.execute_refs("ROLLBACK", &[]).await?;

        let mut base_qr = conn.query_refs("SELECT id, label FROM rb_t", &[]).await?;
        let base_row = base_qr.next().await?.expect("base row");
        assert_eq!(base_row.get_ref(1)?, ValueRef::Str("base"));
        drop(base_qr);

        // 3. ROLLBACK TO SAVEPOINT invalidates cached schema.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn.execute_refs("SAVEPOINT sp1", &[]).await?;
        let _ = conn
            .execute_refs("ALTER TABLE rb_t ADD COLUMN sp_col INT4 DEFAULT 7", &[])
            .await?;
        let _ = conn.prepare("SELECT * FROM rb_t").await?;
        let _ = conn.execute_refs("ROLLBACK TO SAVEPOINT sp1", &[]).await?;
        let after_sp = conn.query_refs("SELECT * FROM rb_t", &[]).await?;
        assert_eq!(after_sp.schema().len(), 2);
        drop(after_sp);
        let _ = conn.execute_refs("COMMIT", &[]).await?;

        // 4. ROLLBACK after an aborted transaction recovers cleanly.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        assert!(conn.execute_refs("SELECT 1 / 0", &[]).await.is_err());
        let _ = conn.execute_refs("ROLLBACK", &[]).await?;

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_query_ddl_cache_invalidation() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let _ = conn
            .execute_batch(
                "CREATE TABLE rb_t (id INT4, label TEXT);
                 INSERT INTO rb_t VALUES (1, 'base');
                 CREATE TABLE rb_t2 (id INT4, label TEXT);
                 INSERT INTO rb_t2 VALUES (1, 'orig');",
            )
            .await?;

        // 1. SELECT ... INTO TEMP executed via query_refs invalidates cached base-table OID.
        let mut before_into = conn.query_refs("SELECT id, label FROM rb_t", &[]).await?;
        assert_eq!(
            before_into.next().await?.expect("row").get_ref(1)?,
            ValueRef::Str("base")
        );
        drop(before_into);

        let mut into_qr = conn
            .query_refs(
                "SELECT 9::INT4 AS id, 'shadow'::TEXT AS label INTO TEMP rb_t",
                &[],
            )
            .await?;
        assert!(into_qr.next().await?.is_none());
        drop(into_qr);

        let mut after_into = conn.query_refs("SELECT id, label FROM rb_t", &[]).await?;
        let shadow_row = after_into.next().await?.expect("shadow row");
        assert_eq!(shadow_row.get_ref(0)?, ValueRef::I32(9));
        assert_eq!(shadow_row.get_ref(1)?, ValueRef::Str("shadow"));
        drop(after_into);

        // 2. Prepared SELECT ... INTO TEMP executed via query_prepared_refs also invalidates.
        let into_stmt = conn
            .prepare("SELECT 10::INT4 AS id, 'prep'::TEXT AS label INTO TEMP rb_t2")
            .await?;
        let _ = conn.prepare("SELECT id, label FROM rb_t2").await?;
        let mut prep_into_qr = conn.query_prepared_refs(&into_stmt, &[]).await?;
        assert!(prep_into_qr.next().await?.is_none());
        drop(prep_into_qr);
        assert!(conn.statement_cache.is_empty());
        let mut after_prep_into = conn.query_refs("SELECT id, label FROM rb_t2", &[]).await?;
        assert_eq!(
            after_prep_into.next().await?.expect("row").get_ref(1)?,
            ValueRef::Str("prep")
        );
        drop(after_prep_into);

        // 3. EXPLAIN ANALYZE CREATE TABLE ... AS via query_refs is not cached and invalidates.
        let mut explain_qr = conn
            .query_refs(
                "EXPLAIN ANALYZE CREATE TABLE explain_t AS SELECT 1 AS v",
                &[],
            )
            .await?;
        assert!(explain_qr.next().await?.is_some());
        drop(explain_qr);
        assert!(conn.statement_cache.is_empty());

        conn.close().await?;
        Ok(())
    }

    async fn assert_base_commit_t(conn: &mut super::Connection) -> Result<()> {
        use super::*;

        assert!(conn.statement_cache.is_empty());
        let prepared = conn.prepare("SELECT * FROM commit_t").await?;
        assert_eq!(
            prepared.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "label"]
        );
        let mut qr = conn.query_refs("SELECT * FROM commit_t", &[]).await?;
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

    async fn run_on_commit_drop_via_sql_tx(conn: &mut super::Connection) -> Result<()> {
        use super::*;
        use rsql_driver::SqlTransaction;

        let mut dyn_conn = DynConnectionRef(conn);
        let mut tx = SqlTransaction::begin(&mut dyn_conn).await?;
        let _ = tx
            .execute(
                "CREATE TEMP TABLE commit_t (id INT4, label TEXT, extra INT4) ON COMMIT DROP",
                (),
            )
            .await?;
        let mut tx_qr = tx.query("SELECT * FROM commit_t", ()).await?;
        assert_eq!(tx_qr.schema().len(), 3);
        assert!(tx_qr.next().await?.is_none());
        drop(tx_qr);
        tx.commit().await
    }

    #[tokio::test]
    async fn test_commit_and_end_cache_invalidation() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let _ = conn
            .execute_batch(
                "CREATE TABLE commit_t (id INT4, label TEXT);
                 INSERT INTO commit_t VALUES (1, 'base');",
            )
            .await?;

        // 1. CREATE TEMP TABLE ... ON COMMIT DROP + COMMIT invalidates cached schema/plan.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn
            .execute_refs(
                "CREATE TEMP TABLE commit_t (id INT4, label TEXT, extra INT4) ON COMMIT DROP",
                &[],
            )
            .await?;
        let _ = conn
            .execute_refs("INSERT INTO commit_t VALUES (2, 'temp', 99)", &[])
            .await?;
        let temp_stmt = conn.prepare("SELECT * FROM commit_t").await?;
        assert_eq!(temp_stmt.schema().len(), 3);
        let mut temp_qr = conn.query_refs("SELECT * FROM commit_t", &[]).await?;
        assert_eq!(temp_qr.schema().len(), 3);
        assert_eq!(
            temp_qr.next().await?.expect("temp row").get_ref(1)?,
            ValueRef::Str("temp")
        );
        drop(temp_qr);
        let _ = conn.execute_refs("COMMIT", &[]).await?;
        assert_base_commit_t(&mut conn).await?;

        // 2. Same ON COMMIT DROP workflow via SqlTransaction::commit without prior prepare.
        run_on_commit_drop_via_sql_tx(&mut conn).await?;
        assert!(conn.statement_cache.is_empty());
        let mut after_tx_qr = conn.query_refs("SELECT * FROM commit_t", &[]).await?;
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
                "ALTER TABLE commit_t ADD COLUMN extra TEXT DEFAULT 'tmp'",
                &[],
            )
            .await?;
        assert_eq!(
            conn.prepare("SELECT * FROM commit_t").await?.schema().len(),
            3
        );
        let mut in_tx = conn.query_refs("SELECT * FROM commit_t", &[]).await?;
        assert_eq!(in_tx.schema().len(), 3);
        let _ = in_tx.next().await?;
        drop(in_tx);
        assert!(conn.execute_refs("SELECT 1 / 0", &[]).await.is_err());
        let _ = conn.execute_refs("COMMIT", &[]).await?;
        assert_base_commit_t(&mut conn).await?;

        // 4. Aborted-transaction DDL + END silently rolls back and invalidates caches.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn
            .execute_refs(
                "CREATE TEMP TABLE commit_t (id INT4, label TEXT, extra INT4)",
                &[],
            )
            .await?;
        assert_eq!(
            conn.prepare("SELECT * FROM commit_t").await?.schema().len(),
            3
        );
        let mut in_tx_end = conn.query_refs("SELECT * FROM commit_t", &[]).await?;
        assert_eq!(in_tx_end.schema().len(), 3);
        assert!(in_tx_end.next().await?.is_none());
        drop(in_tx_end);
        assert!(conn.execute_refs("SELECT 1 / 0", &[]).await.is_err());
        let _ = conn.execute_refs("END", &[]).await?;
        assert_base_commit_t(&mut conn).await?;

        conn.close().await?;
        Ok(())
    }

    #[test]
    fn test_finished_transaction_rejects_reuse() {
        let mut dirty = false;
        let mut cache = super::StatementCache::new(1);
        let mut tx = super::PgTransaction {
            tx: None,
            statement_cache: &mut cache,
            dirty: &mut dirty,
            finished: true,
        };
        assert!(tx.tx_ref().is_err());
        assert!(tx.take_tx().is_err());
        drop(tx);
        assert!(!dirty);
    }

    #[test]
    fn embedded_settings_preserve_user_options() -> Result<()> {
        use super::*;
        let url = format!("{DATABASE_URL}&version=15&port=5439");
        let parsed = Url::parse(&url)?;
        let settings = build_embedded_settings(&parsed, Some("override".to_string()))?;
        assert_eq!(settings.version.to_string(), "^15");
        assert_eq!(settings.port, 5439);
        assert_eq!(settings.password, "override");

        let dangerous = Url::parse(&format!("{DATABASE_URL}&installation_dir=pg-test"))?;
        assert!(build_embedded_settings(&dangerous, None).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn cached_transaction_errors_keep_valid_statements() -> Result<()> {
        use super::*;
        let mut conn = TypedDriver::connect(&Driver, DATABASE_URL).await?;
        let sql = "SELECT 10 / ?::int";
        for query in [true, false] {
            let mut tx = conn.begin_transaction().await?;
            let statement = tx.prepare(sql).await?;
            let params = &[ValueRef::I32(0)];
            if query {
                // A statement with a parameter-count mismatch fails at bind time.
                assert!(tx.query_refs(sql, &[]).await.is_err());
            } else {
                assert!(tx.execute_refs(sql, params).await.is_err());
            }
            assert!(tx.statement_cache.get(statement.effective_sql()).is_some());
            tx.rollback().await?;
        }
        conn.close().await
    }
}
