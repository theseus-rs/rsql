use crate::driver::{build_schema, map_rusqlite_error, schema_matches_stmt};
use rsql_driver::{
    Error, FromRow, FromSql, Params, Result, ResultSchema, Row, UrlExtension, ValueRef,
    may_invalidate_schema,
};
use rusqlite::types::{ToSqlOutput, Value as RusqliteValue, ValueRef as RusqliteValueRef};
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use url::Url;

const LOCAL_SCHEMA_CACHE_MAX: usize = 256;

/// Zero-copy parameter adapter borrowing `ValueRef<'a>` directly into `rusqlite::ToSql` without
/// cloning string or binary payloads.
struct LocalParam<'a>(ValueRef<'a>);

impl rusqlite::ToSql for LocalParam<'_> {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match self.0 {
            ValueRef::Null => ToSqlOutput::Borrowed(RusqliteValueRef::Null),
            ValueRef::Bool(v) => ToSqlOutput::Owned(RusqliteValue::Integer(i64::from(v))),
            ValueRef::I8(v) => ToSqlOutput::Owned(RusqliteValue::Integer(i64::from(v))),
            ValueRef::I16(v) => ToSqlOutput::Owned(RusqliteValue::Integer(i64::from(v))),
            ValueRef::I32(v) => ToSqlOutput::Owned(RusqliteValue::Integer(i64::from(v))),
            ValueRef::I64(v) => ToSqlOutput::Owned(RusqliteValue::Integer(v)),
            ValueRef::U8(v) => ToSqlOutput::Owned(RusqliteValue::Integer(i64::from(v))),
            ValueRef::U16(v) => ToSqlOutput::Owned(RusqliteValue::Integer(i64::from(v))),
            ValueRef::U32(v) => ToSqlOutput::Owned(RusqliteValue::Integer(i64::from(v))),
            ValueRef::U64(v) => {
                let signed = i64::try_from(v)
                    .map_err(|err| rusqlite::Error::ToSqlConversionFailure(Box::new(err)))?;
                ToSqlOutput::Owned(RusqliteValue::Integer(signed))
            }
            ValueRef::F32(v) => ToSqlOutput::Owned(RusqliteValue::Real(f64::from(v))),
            ValueRef::F64(v) => ToSqlOutput::Owned(RusqliteValue::Real(v)),
            ValueRef::Str(v) | ValueRef::Json(v) => {
                ToSqlOutput::Borrowed(RusqliteValueRef::Text(v.as_bytes()))
            }
            ValueRef::Bytes(v) => ToSqlOutput::Borrowed(RusqliteValueRef::Blob(v)),
            other => ToSqlOutput::Owned(RusqliteValue::Text(other.to_string())),
        })
    }
}

/// Zero-copy synchronous [`Row`] wrapping a native `&rusqlite::Row<'_>` directly on the calling
/// thread with no worker-thread IPC and no intermediate chunk copy.
#[derive(Clone, Copy)]
pub struct LocalRusqliteRow<'a> {
    row: &'a rusqlite::Row<'a>,
    schema: &'a ResultSchema,
}

impl fmt::Debug for LocalRusqliteRow<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalRusqliteRow")
            .field("columns", &self.schema.len())
            .finish_non_exhaustive()
    }
}

fn map_rusqlite_row_error(error: rusqlite::Error) -> Error {
    match &error {
        rusqlite::Error::InvalidColumnIndex(_)
        | rusqlite::Error::InvalidColumnName(_)
        | rusqlite::Error::InvalidColumnType(_, _, _)
        | rusqlite::Error::FromSqlConversionFailure(_, _, _) => Error::decode(error.to_string()),
        _ => map_rusqlite_error(error),
    }
}

impl Row for LocalRusqliteRow<'_> {
    #[inline]
    fn schema(&self) -> &ResultSchema {
        self.schema
    }

    #[inline]
    fn len(&self) -> usize {
        self.schema.len()
    }

    #[inline]
    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        match self.row.get_ref(index).map_err(map_rusqlite_row_error)? {
            RusqliteValueRef::Null => Ok(ValueRef::Null),
            RusqliteValueRef::Integer(v) => Ok(ValueRef::I64(v)),
            RusqliteValueRef::Real(v) => Ok(ValueRef::F64(v)),
            RusqliteValueRef::Text(bytes) => Ok(ValueRef::Str(std::str::from_utf8(bytes)?)),
            RusqliteValueRef::Blob(bytes) => Ok(ValueRef::Bytes(bytes)),
        }
    }

    #[inline]
    fn is_null(&self, index: usize) -> Result<bool> {
        Ok(matches!(
            self.row.get_ref(index).map_err(map_rusqlite_row_error)?,
            RusqliteValueRef::Null
        ))
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        match self.row.get_ref(index).map_err(map_rusqlite_row_error)? {
            RusqliteValueRef::Null => Ok(None),
            RusqliteValueRef::Integer(v) => Ok(Some(v != 0)),
            other => bool::from_value_ref(rusqlite_ref_to_value_ref(other)?).map(Some),
        }
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        match self.row.get_ref(index).map_err(map_rusqlite_row_error)? {
            RusqliteValueRef::Null => Ok(None),
            RusqliteValueRef::Integer(v) => i32::try_from(v)
                .map(Some)
                .map_err(|err| Error::decode(err.to_string())),
            other => i32::from_value_ref(rusqlite_ref_to_value_ref(other)?).map(Some),
        }
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        match self.row.get_ref(index).map_err(map_rusqlite_row_error)? {
            RusqliteValueRef::Null => Ok(None),
            RusqliteValueRef::Integer(v) => Ok(Some(v)),
            other => i64::from_value_ref(rusqlite_ref_to_value_ref(other)?).map(Some),
        }
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        match self.row.get_ref(index).map_err(map_rusqlite_row_error)? {
            RusqliteValueRef::Null => Ok(None),
            #[expect(
                clippy::cast_possible_truncation,
                reason = "explicit f64 -> f32 narrowing when caller requests f32"
            )]
            RusqliteValueRef::Real(v) => Ok(Some(v as f32)),
            other => f32::from_value_ref(rusqlite_ref_to_value_ref(other)?).map(Some),
        }
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        match self.row.get_ref(index).map_err(map_rusqlite_row_error)? {
            RusqliteValueRef::Null => Ok(None),
            RusqliteValueRef::Real(v) => Ok(Some(v)),
            other => f64::from_value_ref(rusqlite_ref_to_value_ref(other)?).map(Some),
        }
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        match self.row.get_ref(index).map_err(map_rusqlite_row_error)? {
            RusqliteValueRef::Null => Ok(None),
            RusqliteValueRef::Text(bytes) => Ok(Some(std::str::from_utf8(bytes)?)),
            other => <&str>::from_value_ref(rusqlite_ref_to_value_ref(other)?).map(Some),
        }
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        match self.row.get_ref(index).map_err(map_rusqlite_row_error)? {
            RusqliteValueRef::Null => Ok(None),
            RusqliteValueRef::Blob(bytes) => Ok(Some(bytes)),
            other => <&[u8]>::from_value_ref(rusqlite_ref_to_value_ref(other)?).map(Some),
        }
    }
}

#[inline]
fn rusqlite_ref_to_value_ref(value: RusqliteValueRef<'_>) -> Result<ValueRef<'_>> {
    match value {
        RusqliteValueRef::Null => Ok(ValueRef::Null),
        RusqliteValueRef::Integer(v) => Ok(ValueRef::I64(v)),
        RusqliteValueRef::Real(v) => Ok(ValueRef::F64(v)),
        RusqliteValueRef::Text(bytes) => Ok(ValueRef::Str(std::str::from_utf8(bytes)?)),
        RusqliteValueRef::Blob(bytes) => Ok(ValueRef::Bytes(bytes)),
    }
}

/// Synchronous streaming cursor over a [`LocalStatement`] yielding zero-copy [`LocalRusqliteRow`]s.
pub struct LocalQueryResult<'s> {
    rows: rusqlite::Rows<'s>,
    schema: &'s ResultSchema,
}

impl fmt::Debug for LocalQueryResult<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalQueryResult")
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

impl<'s> LocalQueryResult<'s> {
    /// Returns the shared schema for this result set.
    #[must_use]
    pub const fn schema(&self) -> &'s ResultSchema {
        self.schema
    }

    /// Advances the SQLite cursor to the next row, returning a zero-copy [`LocalRusqliteRow`]
    /// borrowing directly from SQLite's statement buffer.
    ///
    /// # Errors
    /// Returns an error if SQLite fails while stepping the statement.
    #[expect(
        clippy::should_implement_trait,
        reason = "lending cursor returns rows borrowing &mut self, which std::iter::Iterator cannot express"
    )]
    #[inline]
    pub fn next(&mut self) -> Result<Option<LocalRusqliteRow<'_>>> {
        match self.rows.next().map_err(map_rusqlite_error)? {
            Some(row) => Ok(Some(LocalRusqliteRow {
                row,
                schema: self.schema,
            })),
            None => Ok(None),
        }
    }

    /// Decodes all remaining rows into `Vec<T>` via [`FromRow`].
    ///
    /// # Errors
    /// Returns an error if stepping or decoding any row fails.
    pub fn fetch_all_as<T>(&mut self) -> Result<Vec<T>>
    where
        T: for<'a> FromRow<'a>,
    {
        let mut items = Vec::new();
        while let Some(row) = self.next()? {
            items.push(T::from_row(&row)?);
        }
        Ok(items)
    }

    /// Decodes the first row into `T`, returning an error if zero rows are returned.
    ///
    /// # Errors
    /// Returns an error if stepping fails, zero rows are returned, or decoding fails.
    pub fn fetch_one_as<T>(&mut self) -> Result<T>
    where
        T: for<'a> FromRow<'a>,
    {
        let row = self
            .next()?
            .ok_or_else(|| Error::decode("query returned no rows"))?;
        T::from_row(&row)
    }

    /// Decodes the first row into `Some(T)`, or `Ok(None)` if zero rows are returned.
    ///
    /// # Errors
    /// Returns an error if stepping or decoding fails.
    pub fn fetch_optional_as<T>(&mut self) -> Result<Option<T>>
    where
        T: for<'a> FromRow<'a>,
    {
        match self.next()? {
            Some(row) => T::from_row(&row).map(Some),
            None => Ok(None),
        }
    }
}

enum LocalStmtInner<'c> {
    Cached(rusqlite::CachedStatement<'c>),
    Uncached(rusqlite::Statement<'c>),
}

impl<'c> LocalStmtInner<'c> {
    #[inline]
    fn as_stmt_mut(&mut self) -> &mut rusqlite::Statement<'c> {
        match self {
            Self::Cached(stmt) => stmt,
            Self::Uncached(stmt) => stmt,
        }
    }
}

/// Prepared local `rusqlite` statement with cached [`ResultSchema`] for zero-overhead repeated
/// synchronous execution.
pub struct LocalStatement<'c> {
    stmt: LocalStmtInner<'c>,
    schema: Arc<ResultSchema>,
}

impl fmt::Debug for LocalStatement<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalStatement")
            .field("schema", &self.schema)
            .finish_non_exhaustive()
    }
}

impl LocalStatement<'_> {
    /// Returns the shared schema for this prepared statement.
    #[must_use]
    pub const fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    /// Executes this statement with zero-copy `params` and returns affected row count.
    ///
    /// # Errors
    /// Returns an error if parameter binding or execution fails.
    #[inline]
    pub fn execute<P: Params>(&mut self, params: P) -> Result<u64> {
        let refs = params.as_value_refs();
        let rows = self
            .stmt
            .as_stmt_mut()
            .execute(rusqlite::params_from_iter(
                refs.as_ref().iter().copied().map(LocalParam),
            ))
            .map_err(map_rusqlite_error)?;
        Ok(rows as u64)
    }

    /// Executes this statement and returns a zero-copy synchronous [`LocalQueryResult`].
    ///
    /// # Errors
    /// Returns an error if parameter binding or query execution fails.
    #[inline]
    pub fn query<P: Params>(&mut self, params: P) -> Result<LocalQueryResult<'_>> {
        let refs = params.as_value_refs();
        let rows = self
            .stmt
            .as_stmt_mut()
            .query(rusqlite::params_from_iter(
                refs.as_ref().iter().copied().map(LocalParam),
            ))
            .map_err(map_rusqlite_error)?;
        Ok(LocalQueryResult {
            rows,
            schema: &self.schema,
        })
    }
}

/// Direct single-thread synchronous `SQLite` connection exposing `rsql_driver::Row`, `FromRow`,
/// and `Params` directly over `rusqlite` with zero worker-thread IPC and zero chunk copying.
///
/// Unlike the async [`Connection`](crate::Connection), `LocalConnection` is `!Send` / `!Sync`
/// (matching `rusqlite::Connection`), matching raw `rusqlite` performance for embedded, CLI, and
/// single-threaded workloads.
pub struct LocalConnection {
    url: String,
    inner: rusqlite::Connection,
    schema_cache: HashMap<String, Arc<ResultSchema>>,
}

impl fmt::Debug for LocalConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalConnection")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl LocalConnection {
    /// Opens a local synchronous `rusqlite` connection from an `rsql` URL (e.g. `"rusqlite://"`
    /// for in-memory or `"rusqlite:///path/to/db.sqlite3"`).
    ///
    /// # Errors
    /// Returns an error if `url` is invalid or `SQLite` fails to open the database.
    pub fn open(url: &str) -> Result<Self> {
        let parsed_url = Url::parse(url)?;
        let conn = match parsed_url.to_file().ok() {
            Some(path) => rusqlite::Connection::open(path),
            None => rusqlite::Connection::open_in_memory(),
        }
        .map_err(Error::connection_from)?;

        Ok(Self {
            url: url.to_string(),
            inner: conn,
            schema_cache: HashMap::new(),
        })
    }

    /// Returns the URL used to open this connection.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Returns a shared reference to the underlying `rusqlite::Connection`.
    #[must_use]
    pub const fn inner(&self) -> &rusqlite::Connection {
        &self.inner
    }

    /// Returns a mutable reference to the underlying `rusqlite::Connection`.
    #[must_use]
    pub const fn inner_mut(&mut self) -> &mut rusqlite::Connection {
        &mut self.inner
    }

    /// Executes a multi-statement SQL batch.
    ///
    /// # Errors
    /// Returns an error if any statement fails.
    pub fn execute_batch(&mut self, sql: &str) -> Result<()> {
        self.schema_cache.clear();
        self.inner.flush_prepared_statement_cache();
        self.inner.execute_batch(sql).map_err(map_rusqlite_error)
    }

    /// Executes a single SQL statement with zero-copy `params` and returns affected row count.
    ///
    /// # Errors
    /// Returns an error if preparing or executing the statement fails.
    #[inline]
    pub fn execute<P: Params>(&mut self, sql: &str, params: P) -> Result<u64> {
        let refs = params.as_value_refs();
        let invalidates = !self.schema_cache.contains_key(sql) && may_invalidate_schema(sql);
        let rows = if invalidates {
            self.schema_cache.clear();
            self.inner.flush_prepared_statement_cache();
            let mut stmt = self.inner.prepare(sql).map_err(map_rusqlite_error)?;
            stmt.execute(rusqlite::params_from_iter(
                refs.as_ref().iter().copied().map(LocalParam),
            ))
            .map_err(map_rusqlite_error)?
        } else {
            let mut stmt = self.inner.prepare_cached(sql).map_err(map_rusqlite_error)?;
            stmt.execute(rusqlite::params_from_iter(
                refs.as_ref().iter().copied().map(LocalParam),
            ))
            .map_err(map_rusqlite_error)?
        };
        Ok(rows as u64)
    }

    /// Prepares (or reuses from `SQLite`'s statement cache) a [`LocalStatement`] with cached
    /// schema.
    ///
    /// Statements that may alter schema or session state (see [`may_invalidate_schema`]) clear the
    /// connection's schema and statement caches and are prepared uncached.
    ///
    /// # Errors
    /// Returns an error if `SQLite` fails to prepare `sql`.
    #[inline]
    pub fn prepare(&mut self, sql: &str) -> Result<LocalStatement<'_>> {
        if let Some(cached) = self.schema_cache.get(sql) {
            let stmt = self.inner.prepare_cached(sql).map_err(map_rusqlite_error)?;
            let schema = if schema_matches_stmt(cached, &stmt) {
                Arc::clone(cached)
            } else {
                let built = build_schema(&stmt);
                self.schema_cache
                    .insert(sql.to_string(), Arc::clone(&built));
                built
            };
            return Ok(LocalStatement {
                stmt: LocalStmtInner::Cached(stmt),
                schema,
            });
        }

        if may_invalidate_schema(sql) {
            self.schema_cache.clear();
            self.inner.flush_prepared_statement_cache();
            let stmt = self.inner.prepare(sql).map_err(map_rusqlite_error)?;
            let schema = build_schema(&stmt);
            return Ok(LocalStatement {
                stmt: LocalStmtInner::Uncached(stmt),
                schema,
            });
        }

        let stmt = self.inner.prepare_cached(sql).map_err(map_rusqlite_error)?;
        let schema = build_schema(&stmt);
        if self.schema_cache.len() >= LOCAL_SCHEMA_CACHE_MAX {
            self.schema_cache.clear();
        }
        self.schema_cache
            .insert(sql.to_string(), Arc::clone(&schema));
        Ok(LocalStatement {
            stmt: LocalStmtInner::Cached(stmt),
            schema,
        })
    }

    /// Executes `sql` with zero-copy `params` and invokes `f` for each zero-copy
    /// [`LocalRusqliteRow`].
    ///
    /// # Errors
    /// Returns an error if preparing, stepping, or `f` returns an error.
    #[inline]
    pub fn query_each<P, F>(&mut self, sql: &str, params: P, mut f: F) -> Result<()>
    where
        P: Params,
        F: FnMut(&LocalRusqliteRow<'_>) -> Result<()>,
    {
        let mut stmt = self.prepare(sql)?;
        let mut cursor = stmt.query(params)?;
        while let Some(row) = cursor.next()? {
            f(&row)?;
        }
        Ok(())
    }

    /// Executes `sql` with zero-copy `params` and decodes every row into `T` via [`FromRow`].
    ///
    /// # Errors
    /// Returns an error if query execution or decoding fails.
    pub fn query_all_as<T, P>(&mut self, sql: &str, params: P) -> Result<Vec<T>>
    where
        T: for<'a> FromRow<'a>,
        P: Params,
    {
        let mut stmt = self.prepare(sql)?;
        let mut cursor = stmt.query(params)?;
        cursor.fetch_all_as()
    }

    /// Executes `sql` with zero-copy `params` and decodes the first row into `T`.
    ///
    /// # Errors
    /// Returns an error if query execution fails, zero rows are returned, or decoding fails.
    pub fn query_one_as<T, P>(&mut self, sql: &str, params: P) -> Result<T>
    where
        T: for<'a> FromRow<'a>,
        P: Params,
    {
        let mut stmt = self.prepare(sql)?;
        let mut cursor = stmt.query(params)?;
        cursor.fetch_one_as()
    }

    /// Executes `sql` with zero-copy `params` and decodes the first row into `Option<T>`.
    ///
    /// # Errors
    /// Returns an error if query execution or decoding fails.
    pub fn query_optional_as<T, P>(&mut self, sql: &str, params: P) -> Result<Option<T>>
    where
        T: for<'a> FromRow<'a>,
        P: Params,
    {
        let mut stmt = self.prepare(sql)?;
        let mut cursor = stmt.query(params)?;
        cursor.fetch_optional_as()
    }

    /// Starts a synchronous `SQLite` transaction wrapping `rusqlite::Transaction`.
    ///
    /// Dropping the returned [`LocalTransaction`] without calling
    /// [`commit`](LocalTransaction::commit) automatically rolls back synchronously.
    ///
    /// # Errors
    /// Returns an error if starting the transaction fails.
    pub fn begin(&mut self) -> Result<LocalTransaction<'_>> {
        let tx = self.inner.transaction().map_err(map_rusqlite_error)?;
        Ok(LocalTransaction {
            tx: Some(tx),
            schema_cache: &mut self.schema_cache,
        })
    }

    /// Closes this connection cleanly, returning any SQLite close error.
    ///
    /// # Errors
    /// Returns an error if SQLite fails to close the connection.
    pub fn close(self) -> Result<()> {
        self.inner.close().map_err(map_close_error)
    }
}

fn map_close_error((_connection, error): (rusqlite::Connection, rusqlite::Error)) -> Error {
    map_rusqlite_error(error)
}

/// Synchronous `SQLite` transaction wrapping `rusqlite::Transaction` with automatic rollback on
/// [`Drop`].
pub struct LocalTransaction<'c> {
    tx: Option<rusqlite::Transaction<'c>>,
    schema_cache: &'c mut HashMap<String, Arc<ResultSchema>>,
}

impl fmt::Debug for LocalTransaction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalTransaction").finish_non_exhaustive()
    }
}

impl Drop for LocalTransaction<'_> {
    fn drop(&mut self) {
        self.schema_cache.clear();
        if let Some(tx) = &self.tx {
            tx.flush_prepared_statement_cache();
        }
    }
}

impl LocalTransaction<'_> {
    fn tx_ref(&self) -> Result<&rusqlite::Transaction<'_>> {
        self.tx
            .as_ref()
            .ok_or_else(|| Error::connection("local rusqlite transaction is already finished"))
    }

    /// Executes a SQL statement with zero-copy `params` inside this transaction.
    ///
    /// # Errors
    /// Returns an error if preparing or executing the statement fails.
    #[inline]
    pub fn execute<P: Params>(&mut self, sql: &str, params: P) -> Result<u64> {
        let refs = params.as_value_refs();
        let invalidates = !self.schema_cache.contains_key(sql) && may_invalidate_schema(sql);
        let rows = if invalidates {
            self.schema_cache.clear();
            let tx = self.tx_ref()?;
            tx.flush_prepared_statement_cache();
            let mut stmt = tx.prepare(sql).map_err(map_rusqlite_error)?;
            stmt.execute(rusqlite::params_from_iter(
                refs.as_ref().iter().copied().map(LocalParam),
            ))
            .map_err(map_rusqlite_error)?
        } else {
            let mut stmt = self
                .tx_ref()?
                .prepare_cached(sql)
                .map_err(map_rusqlite_error)?;
            stmt.execute(rusqlite::params_from_iter(
                refs.as_ref().iter().copied().map(LocalParam),
            ))
            .map_err(map_rusqlite_error)?
        };
        Ok(rows as u64)
    }

    /// Executes `sql` with zero-copy `params` and invokes `f` for each zero-copy
    /// [`LocalRusqliteRow`].
    ///
    /// # Errors
    /// Returns an error if preparing, stepping, or `f` returns an error.
    #[inline]
    pub fn query_each<P, F>(&mut self, sql: &str, params: P, mut f: F) -> Result<()>
    where
        P: Params,
        F: FnMut(&LocalRusqliteRow<'_>) -> Result<()>,
    {
        let invalidates = !self.schema_cache.contains_key(sql) && may_invalidate_schema(sql);
        let mut stmt_inner = if invalidates {
            self.schema_cache.clear();
            let tx = self.tx_ref()?;
            tx.flush_prepared_statement_cache();
            LocalStmtInner::Uncached(tx.prepare(sql).map_err(map_rusqlite_error)?)
        } else {
            LocalStmtInner::Cached(
                self.tx_ref()?
                    .prepare_cached(sql)
                    .map_err(map_rusqlite_error)?,
            )
        };
        let stmt = stmt_inner.as_stmt_mut();
        let schema = build_schema(stmt);
        let refs = params.as_value_refs();
        let mut rows = stmt
            .query(rusqlite::params_from_iter(
                refs.as_ref().iter().copied().map(LocalParam),
            ))
            .map_err(map_rusqlite_error)?;
        while let Some(row) = rows.next().map_err(map_rusqlite_error)? {
            let view = LocalRusqliteRow {
                row,
                schema: &schema,
            };
            f(&view)?;
        }
        Ok(())
    }

    /// Commits this transaction.
    ///
    /// # Errors
    /// Returns an error if committing fails.
    pub fn commit(mut self) -> Result<()> {
        self.schema_cache.clear();
        let tx = self
            .tx
            .take()
            .ok_or_else(|| Error::connection("local rusqlite transaction is already finished"))?;
        tx.flush_prepared_statement_cache();
        tx.commit().map_err(map_rusqlite_error)
    }

    /// Explicitly rolls back this transaction.
    ///
    /// # Errors
    /// Returns an error if rolling back fails.
    pub fn rollback(mut self) -> Result<()> {
        self.schema_cache.clear();
        let tx = self
            .tx
            .take()
            .ok_or_else(|| Error::connection("local rusqlite transaction is already finished"))?;
        tx.flush_prepared_statement_cache();
        tx.rollback().map_err(map_rusqlite_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Driver;
    use rsql_driver::{RowExt, Value};

    fn setup_items_connection() -> Result<LocalConnection> {
        let mut conn = Driver.connect_local("rusqlite://")?;
        conn.execute_batch(
            "CREATE TABLE items (
                id INTEGER PRIMARY KEY,
                flag INTEGER,
                score REAL,
                name TEXT,
                note TEXT,
                payload BLOB
            );",
        )?;

        let blob = vec![0xdeu8, 0xad, 0xbe, 0xef];
        let affected = conn.execute(
            "INSERT INTO items (id, flag, score, name, note, payload) VALUES (?, ?, ?, ?, ?, ?)",
            (1i64, true, 9.5f64, "Alice", None::<&str>, &blob),
        )?;
        assert_eq!(affected, 1);

        let mut ins_stmt = conn.prepare(
            "INSERT INTO items (id, flag, score, name, note, payload) VALUES (?, ?, ?, ?, ?, ?)",
        )?;
        assert!(format!("{ins_stmt:?}").contains("LocalStatement"));
        assert_eq!(
            ins_stmt.execute((2i32, false, 4.25f32, "Bob", Some("vip"), &blob))?,
            1
        );
        drop(ins_stmt);
        Ok(conn)
    }

    #[test]
    fn test_local_connection_cursor_and_types() -> Result<()> {
        let mut conn = setup_items_connection()?;
        assert_eq!(conn.url(), "rusqlite://");
        assert!(format!("{conn:?}").contains("LocalConnection"));
        assert!(conn.inner().is_autocommit());
        assert!(conn.inner_mut().is_autocommit());

        let blob = vec![0xdeu8, 0xad, 0xbe, 0xef];
        let mut sel =
            conn.prepare("SELECT id, flag, score, name, note, payload FROM items ORDER BY id")?;
        assert_eq!(sel.schema().len(), 6);
        let mut cursor = sel.query(())?;
        assert!(format!("{cursor:?}").contains("LocalQueryResult"));
        assert_eq!(cursor.schema().len(), 6);

        let r1 = cursor.next()?.expect("row 1");
        assert!(format!("{r1:?}").contains("LocalRusqliteRow"));
        assert_eq!(r1.len(), 6);
        assert_eq!(r1.get::<i64>(0)?, 1);
        assert_eq!(r1.get::<i32>(0)?, 1);
        assert!(r1.get::<bool>(1)?);
        assert!((r1.get::<f64>(2)? - 9.5).abs() < f64::EPSILON);
        assert!((r1.get::<f32>(2)? - 9.5).abs() < f32::EPSILON);
        assert_eq!(r1.get::<&str>(3)?, "Alice");
        assert!(r1.is_null(4)?);
        assert_eq!(r1.get::<Option<&str>>(4)?, None);
        assert_eq!(r1.get::<&[u8]>(5)?, &blob);
        assert_eq!(
            r1.to_owned_values()?,
            vec![
                Value::I64(1),
                Value::I64(1),
                Value::F64(9.5),
                Value::String("Alice".to_string()),
                Value::Null,
                Value::Bytes(blob.clone()),
            ]
        );
        assert!(r1.get_ref(99).is_err());

        let r2 = cursor.next()?.expect("row 2");
        let tuple: (i64, bool, f64, &str, Option<&str>, &[u8]) = r2.decode()?;
        assert_eq!(tuple, (2, false, 4.25, "Bob", Some("vip"), blob.as_slice()));
        assert!(cursor.next()?.is_none());
        drop(cursor);
        drop(sel);

        conn.close()?;
        Ok(())
    }

    #[test]
    fn test_local_connection_query_helpers() -> Result<()> {
        let mut conn = setup_items_connection()?;
        let mut sum = 0i64;
        conn.query_each("SELECT id, name FROM items WHERE id >= ?", (1i64,), |row| {
            sum += row.get::<i64>(0)?;
            assert_ne!(row.get::<&str>(1)?, "");
            Ok(())
        })?;
        assert_eq!(sum, 3);

        let all: Vec<(i64, String)> =
            conn.query_all_as("SELECT id, name FROM items ORDER BY id", ())?;
        assert_eq!(all, vec![(1, "Alice".to_string()), (2, "Bob".to_string())]);
        assert_eq!(
            conn.query_one_as::<(String,), _>("SELECT name FROM items WHERE id = ?", (2i64,))?,
            ("Bob".to_string(),)
        );
        assert_eq!(
            conn.query_optional_as::<(String,), _>(
                "SELECT name FROM items WHERE id = ?",
                (999i64,)
            )?,
            None
        );
        assert!(
            conn.query_one_as::<(String,), _>("SELECT name FROM items WHERE id = ?", (999i64,))
                .is_err()
        );

        conn.close()?;
        Ok(())
    }

    #[test]
    fn test_local_connection_ddl_invalidation_and_decode_error() -> Result<()> {
        let mut conn = Driver.connect_local("rusqlite://")?;
        conn.execute("CREATE TABLE t (id INTEGER, a TEXT)", ())?;
        conn.execute("INSERT INTO t VALUES (1, 'x')", ())?;

        let stmt1 = conn.prepare("SELECT * FROM t")?;
        assert_eq!(
            stmt1.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "a"]
        );
        drop(stmt1);

        // Recreate table with same column count (2) but renamed second column
        conn.execute("DROP TABLE t", ())?;
        conn.execute("CREATE TABLE t (id INTEGER, b TEXT)", ())?;
        conn.execute("INSERT INTO t VALUES (2, 'y')", ())?;

        let mut stmt2 = conn.prepare("SELECT * FROM t")?;
        assert_eq!(
            stmt2.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "b"]
        );
        let mut cursor = stmt2.query(())?;
        let row = cursor.next()?.expect("row");
        assert!(matches!(
            row.get_ref(99).map_err(Error::into_kind),
            Err(rsql_driver::ErrorKind::Decode(_))
        ));
        drop(cursor);
        drop(stmt2);

        conn.close()?;
        Ok(())
    }

    #[test]
    fn test_local_all_param_types_file_open_and_typed_getters() -> Result<()> {
        let path =
            std::env::temp_dir().join(format!("rsql_local_test_{}.sqlite3", std::process::id()));
        let normalized = path.to_string_lossy().replace('\\', "/");
        let url = format!("rusqlite:///{}", normalized.trim_start_matches('/'));
        let mut conn = Driver.connect_local(&url)?;
        conn.execute_batch("CREATE TABLE t (i INTEGER, r REAL, s TEXT, b BLOB, n TEXT);")?;
        conn.execute(
            "INSERT INTO t VALUES (?, ?, ?, ?, ?)",
            (1i8, 2.5f64, 123i128, b"ab".as_slice(), None::<&str>),
        )?;
        conn.execute(
            "INSERT INTO t VALUES (?, ?, ?, ?, ?)",
            (2i16, 3u8, 4u16, 5u32, 6u64),
        )?;
        assert!(
            conn.execute("INSERT INTO t (i) VALUES (?)", (u64::MAX,))
                .is_err()
        );

        let opt: Option<(i64,)> = conn.query_optional_as("SELECT i FROM t WHERE i = ?", (1i64,))?;
        assert_eq!(opt, Some((1,)));

        let mut stmt = conn.prepare("SELECT i, r, s, b, n FROM t ORDER BY rowid")?;
        let mut cur = stmt.query(())?;
        let r0 = cur.next()?.expect("row 0");
        assert_eq!(r0.schema().len(), 5);
        // Null column typed getters
        assert_eq!(r0.get_bool(4)?, None);
        assert_eq!(r0.get_i32(4)?, None);
        assert_eq!(r0.get_i64(4)?, None);
        assert_eq!(r0.get_f32(4)?, None);
        assert_eq!(r0.get_f64(4)?, None);
        assert_eq!(r0.get_str(4)?, None);
        assert_eq!(r0.get_bytes(4)?, None);
        // Cross-type fallback arms exercising rusqlite_ref_to_value_ref
        assert!(r0.get_bool(2).is_err());
        assert!(r0.get_i32(1).is_err());
        assert!(r0.get_i64(2).is_err());
        assert!(r0.get_f32(0).is_err());
        assert!(r0.get_f64(0).is_err());
        assert!(r0.get_str(0).is_err());
        assert!(r0.get_bytes(0).is_err());
        assert!(r0.get_bytes(2).is_err());
        assert!(r0.get_bool(3).is_err());
        assert!(r0.get_bool(99).is_err());
        drop(cur);
        drop(stmt);

        // Overflow i32 on large integer
        let mut big_stmt = conn.prepare("SELECT 999999999999 AS big")?;
        let mut big_cur = big_stmt.query(())?;
        let big_row = big_cur.next()?.expect("big row");
        assert!(big_row.get_i32(0).is_err());
        drop(big_cur);
        drop(big_stmt);

        // execute_batch DDL clears schema_cache when non-empty
        conn.execute_batch("CREATE TABLE t2 (x INTEGER);")?;
        // Trigger rusqlite_ref_to_value_ref(Null) and invalid file open error
        assert_eq!(
            rusqlite_ref_to_value_ref(RusqliteValueRef::Null)?,
            ValueRef::Null
        );
        assert!(
            Driver
                .connect_local("rusqlite:///nonexistent_dir_rsql/test.sqlite3")
                .is_err()
        );
        // Exercise schema cache eviction and map_rusqlite_row_error fallback
        for i in 0..=LOCAL_SCHEMA_CACHE_MAX {
            let _ = conn.prepare(&format!("SELECT {i} AS c{i}"))?;
        }
        let _ = map_rusqlite_row_error(rusqlite::Error::QueryReturnedNoRows);

        conn.close()?;
        std::fs::remove_file(&path)?;
        Ok(())
    }

    #[test]
    fn test_local_transaction_commit_rollback_and_drop() -> Result<()> {
        let mut conn = setup_items_connection()?;

        // Commit persists changes
        let mut tx = conn.begin()?;
        assert!(format!("{tx:?}").contains("LocalTransaction"));
        assert_eq!(
            tx.execute(
                "INSERT INTO items (id, flag, score, name, note, payload) VALUES (?, ?, ?, ?, ?, ?)",
                (3i64, true, 1.0f64, "Carol", None::<&str>, &[1u8][..]),
            )?,
            1
        );
        let mut seen = 0usize;
        tx.query_each("SELECT id FROM items WHERE id = ?", (3i64,), |row| {
            assert_eq!(row.get::<i64>(0)?, 3);
            seen += 1;
            Ok(())
        })?;
        assert_eq!(seen, 1);
        tx.commit()?;

        // Explicit rollback reverts changes
        let mut tx = conn.begin()?;
        let _ = tx.execute(
            "INSERT INTO items (id, flag, score, name, note, payload) VALUES (?, ?, ?, ?, ?, ?)",
            (4i64, false, 2.0f64, "Dave", None::<&str>, &[2u8][..]),
        )?;
        tx.rollback()?;

        // Drop without commit rolls back automatically
        let mut tx = conn.begin()?;
        let _ = tx.execute(
            "INSERT INTO items (id, flag, score, name, note, payload) VALUES (?, ?, ?, ?, ?, ?)",
            (5i64, false, 3.0f64, "Eve", None::<&str>, &[3u8][..]),
        )?;
        drop(tx);

        let ids: Vec<(i64,)> = conn.query_all_as("SELECT id FROM items ORDER BY id", ())?;
        assert_eq!(ids, vec![(1,), (2,), (3,)]);

        conn.close()?;
        Ok(())
    }

    #[test]
    fn test_local_transaction_ddl_and_external_schema_changes() -> Result<()> {
        let mut conn = Driver.connect_local("rusqlite://")?;
        conn.execute("CREATE TABLE items (id INTEGER)", ())?;
        let sql = "SELECT * FROM items";
        assert_eq!(conn.prepare(sql)?.schema().len(), 1);

        // Changes through the raw connection bypass the wrapper's schema cache.
        conn.inner_mut()
            .execute_batch("ALTER TABLE items ADD COLUMN name TEXT")
            .map_err(map_rusqlite_error)?;
        conn.inner_mut().flush_prepared_statement_cache();
        assert_eq!(conn.prepare(sql)?.schema().len(), 2);

        let mut tx = conn.begin()?;
        tx.execute("ALTER TABLE items ADD COLUMN price INTEGER", ())?;
        let mut columns = Vec::new();
        tx.query_each("PRAGMA table_info(items)", (), |row| {
            columns.push(row.get::<String>(1)?);
            Ok(())
        })?;
        assert_eq!(columns, ["id", "name", "price"]);
        tx.rollback()?;
        assert_eq!(conn.prepare(sql)?.schema().len(), 2);
        Ok(())
    }

    #[test]
    fn test_local_connection_rollback_and_query_ddl_invalidation() -> Result<()> {
        let mut conn = Driver.connect_local("rusqlite://")?;
        conn.execute("CREATE TABLE rb_local (id INTEGER)", ())?;
        conn.execute("INSERT INTO rb_local VALUES (1)", ())?;

        // 1. Transactional DDL + ROLLBACK clears cached schema.
        conn.execute("BEGIN", ())?;
        conn.execute("ALTER TABLE rb_local ADD COLUMN extra TEXT", ())?;
        let in_tx = conn.prepare("SELECT * FROM rb_local")?;
        assert_eq!(in_tx.schema().len(), 2);
        drop(in_tx);
        conn.execute("ROLLBACK", ())?;
        assert!(conn.schema_cache.is_empty());

        let after_rb = conn.prepare("SELECT * FROM rb_local")?;
        assert_eq!(
            after_rb.schema().column_names().collect::<Vec<_>>(),
            vec!["id"]
        );
        drop(after_rb);
        assert_eq!(conn.schema_cache.len(), 1);

        // 2. DDL / PRAGMA executed via prepare / query_each clears caches and is never cached.
        let row_count = std::cell::Cell::new(0usize);
        let count_rows = |_: &LocalRusqliteRow<'_>| {
            row_count.set(row_count.get() + 1);
            Ok(())
        };
        conn.query_each(
            "ALTER TABLE rb_local ADD COLUMN b TEXT DEFAULT 'ok'",
            (),
            count_rows,
        )?;
        assert_eq!(row_count.get(), 0);
        assert!(conn.schema_cache.is_empty());

        let mut after_ddl = conn.prepare("SELECT * FROM rb_local")?;
        assert_eq!(
            after_ddl.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "b"]
        );
        let rows: Vec<(i64, String)> = after_ddl.query(())?.fetch_all_as()?;
        assert_eq!(rows, vec![(1, "ok".to_string())]);
        drop(after_ddl);

        conn.query_each("PRAGMA table_info(rb_local)", (), count_rows)?;
        assert_eq!(row_count.get(), 2);
        assert!(conn.schema_cache.is_empty());

        // Direct prepare + execute on an invalidating DDL statement exercises LocalStmtInner::Uncached::execute
        let mut ddl_stmt = conn.prepare("ALTER TABLE rb_local ADD COLUMN c INTEGER DEFAULT 0")?;
        let _ = ddl_stmt.execute(())?;
        drop(ddl_stmt);
        assert!(conn.schema_cache.is_empty());
        let with_c = conn.prepare("SELECT * FROM rb_local")?;
        assert_eq!(
            with_c.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "b", "c"]
        );
        drop(with_c);

        conn.close()?;
        Ok(())
    }

    #[test]
    fn test_finished_local_transaction() {
        let mut cache = HashMap::new();
        let tx = LocalTransaction {
            tx: None,
            schema_cache: &mut cache,
        };
        assert!(tx.tx_ref().is_err());
        assert!(tx.commit().is_err());
        let tx = LocalTransaction {
            tx: None,
            schema_cache: &mut cache,
        };
        assert!(tx.rollback().is_err());
    }

    #[test]
    fn close_reports_the_sqlite_failure() {
        let conn = rusqlite::Connection::open_in_memory().expect("connection");
        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("outstanding statement".to_string()),
        );
        let error = map_close_error((conn, busy));
        assert!(error.to_string().contains("outstanding statement"));
    }
}
