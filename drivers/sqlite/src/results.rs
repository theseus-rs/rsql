use futures_util::Stream;
use rsql_driver::{
    ColumnInfo, DataType, Error, FromSql, QueryResult, Result, ResultSchema, Row, TypedQueryResult,
    ValueRef,
};
use sqlx::sqlite::{Sqlite, SqliteColumn, SqliteRow};
use sqlx::{Column, Decode, Row as SqlxRow, TypeInfo, ValueRef as SqlxValueRef};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

pub(crate) type SqliteRowStream<'c> =
    Pin<Box<dyn Stream<Item = core::result::Result<SqliteRow, sqlx::Error>> + Send + 'c>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SqliteDeclaredKind {
    Integer,
    Real,
    Text,
    Blob,
    Dynamic,
}

pub(crate) fn build_schema_and_declared(
    columns: &[SqliteColumn],
    nullable: Option<&[Option<bool>]>,
) -> (Arc<ResultSchema>, Arc<[SqliteDeclaredKind]>) {
    let mut infos = Vec::with_capacity(columns.len());
    let mut declared = Vec::with_capacity(columns.len());

    for (idx, column) in columns.iter().enumerate() {
        let native_type = column.type_info().name();
        let (data_type, kind) = match native_type {
            "INTEGER" => (DataType::I64, SqliteDeclaredKind::Integer),
            "REAL" => (DataType::F64, SqliteDeclaredKind::Real),
            "TEXT" => (DataType::Str, SqliteDeclaredKind::Text),
            "BLOB" => (DataType::Bytes, SqliteDeclaredKind::Blob),
            "BOOLEAN" => (DataType::Bool, SqliteDeclaredKind::Dynamic),
            _ => (DataType::Unknown, SqliteDeclaredKind::Dynamic),
        };
        let is_nullable = nullable.and_then(|slice| slice.get(idx).copied().flatten());
        infos.push(ColumnInfo::with_type(
            column.name(),
            data_type,
            native_type,
            is_nullable,
        ));
        declared.push(kind);
    }

    (ResultSchema::new(infos), declared.into())
}

/// Active `SQLite` (`sqlx`) row providing direct zero-copy typed getters and dynamic [`ValueRef`]
/// views straight from the underlying `sqlx::sqlite::SqliteRow`.
#[derive(Debug)]
pub struct SqliteRowView {
    row: SqliteRow,
    schema: Arc<ResultSchema>,
    declared: Arc<[SqliteDeclaredKind]>,
}

impl Row for SqliteRowView {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn len(&self) -> usize {
        self.declared.len()
    }

    #[inline]
    fn is_null(&self, index: usize) -> Result<bool> {
        let raw = self.row.try_get_raw(index).map_err(Error::decode_from)?;
        Ok(raw.is_null())
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        if self.declared.get(index) == Some(&SqliteDeclaredKind::Integer) {
            match decode_direct::<bool>(&self.row, index, "INTEGER")? {
                DirectDecode::Null => return Ok(None),
                DirectDecode::Value(v) => return Ok(Some(v)),
                DirectDecode::Fallback => {}
            }
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => bool::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        if self.declared.get(index) == Some(&SqliteDeclaredKind::Integer) {
            match decode_direct::<i32>(&self.row, index, "INTEGER")? {
                DirectDecode::Null => return Ok(None),
                DirectDecode::Value(v) => return Ok(Some(v)),
                DirectDecode::Fallback => {}
            }
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => i32::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        if self.declared.get(index) == Some(&SqliteDeclaredKind::Integer) {
            match decode_direct::<i64>(&self.row, index, "INTEGER")? {
                DirectDecode::Null => return Ok(None),
                DirectDecode::Value(v) => return Ok(Some(v)),
                DirectDecode::Fallback => {}
            }
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => i64::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        if self.declared.get(index) == Some(&SqliteDeclaredKind::Real) {
            match decode_direct::<f32>(&self.row, index, "REAL")? {
                DirectDecode::Null => return Ok(None),
                DirectDecode::Value(v) => return Ok(Some(v)),
                DirectDecode::Fallback => {}
            }
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => f32::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        if self.declared.get(index) == Some(&SqliteDeclaredKind::Real) {
            match decode_direct::<f64>(&self.row, index, "REAL")? {
                DirectDecode::Null => return Ok(None),
                DirectDecode::Value(v) => return Ok(Some(v)),
                DirectDecode::Fallback => {}
            }
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => f64::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        if self.declared.get(index) == Some(&SqliteDeclaredKind::Text) {
            match decode_direct::<&str>(&self.row, index, "TEXT")? {
                DirectDecode::Null => return Ok(None),
                DirectDecode::Value(v) => return Ok(Some(v)),
                DirectDecode::Fallback => {}
            }
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => <&str>::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        if self.declared.get(index) == Some(&SqliteDeclaredKind::Blob) {
            match decode_direct::<&[u8]>(&self.row, index, "BLOB")? {
                DirectDecode::Null => return Ok(None),
                DirectDecode::Value(v) => return Ok(Some(v)),
                DirectDecode::Fallback => {}
            }
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => <&[u8]>::from_value_ref(value).map(Some),
        }
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let declared_kind = *self
            .declared
            .get(index)
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))?;

        let raw = self.row.try_get_raw(index).map_err(Error::decode_from)?;
        if raw.is_null() {
            return Ok(ValueRef::Null);
        }

        let runtime_type = raw.type_info().into_owned();
        self.decode_value(index, declared_kind, runtime_type.name(), raw)
    }
}

impl SqliteRowView {
    fn decode_value<'r>(
        &'r self,
        index: usize,
        declared_kind: SqliteDeclaredKind,
        runtime_type: &str,
        raw: sqlx::sqlite::SqliteValueRef<'r>,
    ) -> Result<ValueRef<'r>> {
        match runtime_type {
            "NULL" => Ok(ValueRef::Null),
            "TEXT" | "DATE" | "TIME" | "DATETIME" => {
                let text = <&str as Decode<'_, Sqlite>>::decode(raw).map_err(Error::decode_from)?;
                Ok(ValueRef::Str(text))
            }
            "BLOB" => {
                let bytes =
                    <&[u8] as Decode<'_, Sqlite>>::decode(raw).map_err(Error::decode_from)?;
                Ok(ValueRef::Bytes(bytes))
            }
            "INTEGER" => {
                let value = <i64 as Decode<'_, Sqlite>>::decode(raw).map_err(Error::decode_from)?;
                if declared_kind == SqliteDeclaredKind::Integer {
                    Ok(ValueRef::I64(value))
                } else {
                    Ok(narrow_sqlite_int(value))
                }
            }
            "REAL" => {
                let value = <f64 as Decode<'_, Sqlite>>::decode(raw).map_err(Error::decode_from)?;
                if declared_kind == SqliteDeclaredKind::Real || value.abs() > f64::from(f32::MAX) {
                    Ok(ValueRef::F64(value))
                } else {
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "matches SQLite dynamic expression float narrowing when column is undeclared"
                    )]
                    let narrowed = value as f32;
                    Ok(ValueRef::F32(narrowed))
                }
            }
            "BOOLEAN" => {
                let value =
                    <bool as Decode<'_, Sqlite>>::decode(raw).map_err(Error::decode_from)?;
                Ok(ValueRef::Bool(value))
            }
            other => {
                let col_name = self
                    .schema
                    .column(index)
                    .map_or_else(String::new, |c| c.name().to_string());
                Err(Error::unsupported_column_type(col_name, other))
            }
        }
    }
}

enum DirectDecode<T> {
    Null,
    Value(T),
    Fallback,
}

/// Decodes directly when the cell is `NULL` or its runtime SQLite storage class matches
/// `expected_runtime`. Returns `Ok(DirectDecode::Fallback)` on dynamic-affinity mismatch so the
/// caller falls back to strict `FromSql` decoding without triggering SQLite's silent C coercions
/// or `borrowed_blob` mutation.
#[inline]
fn decode_direct<'r, T: Decode<'r, Sqlite>>(
    row: &'r SqliteRow,
    index: usize,
    expected_runtime: &str,
) -> Result<DirectDecode<T>> {
    let raw = row.try_get_raw(index).map_err(Error::decode_from)?;
    if raw.is_null() {
        return Ok(DirectDecode::Null);
    }
    if raw.type_info().name() != expected_runtime {
        return Ok(DirectDecode::Fallback);
    }
    T::decode(raw)
        .map(DirectDecode::Value)
        .map_err(Error::decode_from)
}

fn narrow_sqlite_int(value: i64) -> ValueRef<'static> {
    if let Ok(v) = i8::try_from(value) {
        ValueRef::I8(v)
    } else if let Ok(v) = i16::try_from(value) {
        ValueRef::I16(v)
    } else if let Ok(v) = i32::try_from(value) {
        ValueRef::I32(v)
    } else {
        ValueRef::I64(value)
    }
}

/// Streaming query result for the `SQLite` (`sqlx`) driver holding at most one active `SqliteRow`.
pub struct SqliteQueryResult<'c> {
    schema: Arc<ResultSchema>,
    declared: Arc<[SqliteDeclaredKind]>,
    stream: Option<SqliteRowStream<'c>>,
    prefetched: Option<SqliteRow>,
    active: Option<SqliteRowView>,
}

impl std::fmt::Debug for SqliteQueryResult<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteQueryResult")
            .field("schema", &self.schema)
            .field("has_prefetched", &self.prefetched.is_some())
            .field("has_active", &self.active.is_some())
            .finish_non_exhaustive()
    }
}

impl<'c> SqliteQueryResult<'c> {
    pub(crate) const fn new(
        schema: Arc<ResultSchema>,
        declared: Arc<[SqliteDeclaredKind]>,
        prefetched: Option<SqliteRow>,
        stream: Option<SqliteRowStream<'c>>,
    ) -> Self {
        Self {
            schema,
            declared,
            stream,
            prefetched,
            active: None,
        }
    }

    fn set_active_row(&mut self, row: SqliteRow) {
        if let Some(view) = &mut self.active {
            view.row = row;
            return;
        }
        let row_cols = row.columns();
        let schema_drifted = self.declared.len() != row_cols.len()
            || self
                .schema
                .columns()
                .iter()
                .zip(row_cols.iter())
                .any(|(expected, actual)| {
                    expected.name() != actual.name()
                        || expected.native_type() != actual.type_info().name()
                });
        if schema_drifted && !row_cols.is_empty() {
            let (schema, declared) = build_schema_and_declared(row_cols, None);
            self.schema = schema;
            self.declared = declared;
        }
        self.active = Some(SqliteRowView {
            row,
            schema: Arc::clone(&self.schema),
            declared: Arc::clone(&self.declared),
        });
    }
}

impl QueryResult for SqliteQueryResult<'_> {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(row) = this.prefetched.take() {
            this.set_active_row(row);
            return Poll::Ready(Ok(true));
        }

        let Some(stream) = &mut this.stream else {
            this.active = None;
            return Poll::Ready(Ok(false));
        };

        match stream.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(row))) => {
                this.set_active_row(row);
                Poll::Ready(Ok(true))
            }
            Poll::Ready(Some(Err(err))) => {
                this.active = None;
                this.stream = None;
                Poll::Ready(Err(crate::driver::map_sqlx_error(err)))
            }
            Poll::Ready(None) => {
                this.active = None;
                this.stream = None;
                Poll::Ready(Ok(false))
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.active.as_ref().map(|view| view as &dyn Row)
    }
}

impl TypedQueryResult for SqliteQueryResult<'_> {
    type Row<'r>
        = SqliteRowView
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&Self::Row<'_>> {
        self.active.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use rsql_driver::QueryResultExt;

    #[test]
    fn test_narrow_sqlite_int_boundaries() {
        assert_eq!(narrow_sqlite_int(0), ValueRef::I8(0));
        assert_eq!(narrow_sqlite_int(127), ValueRef::I8(127));
        assert_eq!(narrow_sqlite_int(-128), ValueRef::I8(-128));
        assert_eq!(narrow_sqlite_int(128), ValueRef::I16(128));
        assert_eq!(narrow_sqlite_int(32_767), ValueRef::I16(32_767));
        assert_eq!(narrow_sqlite_int(32_768), ValueRef::I32(32_768));
        assert_eq!(
            narrow_sqlite_int(2_147_483_647),
            ValueRef::I32(2_147_483_647)
        );
        assert_eq!(
            narrow_sqlite_int(2_147_483_648),
            ValueRef::I64(2_147_483_648)
        );
    }

    #[test]
    fn test_build_schema_and_declared_empty() {
        let (schema, declared) = build_schema_and_declared(&[], None);
        assert!(schema.is_empty());
        assert!(declared.is_empty());
    }

    #[tokio::test]
    async fn test_sqlite_query_result_error_and_finished_streams() -> Result<()> {
        let err_stream: SqliteRowStream<'static> = Box::pin(stream::iter([Err(
            sqlx::Error::Protocol("broken".to_string()),
        )]));
        let mut failing =
            SqliteQueryResult::new(ResultSchema::empty(), Arc::from([]), None, Some(err_stream));
        assert!(failing.next().await.is_err());
        assert!(failing.next().await?.is_none());

        let empty_stream: SqliteRowStream<'static> = Box::pin(stream::empty());
        let mut drained = SqliteQueryResult::new(
            ResultSchema::empty(),
            Arc::from([]),
            None,
            Some(empty_stream),
        );
        assert!(drained.next().await?.is_none());

        // Exercise lazy schema/declared initialization in set_active_row when declared is empty
        let mut conn = <sqlx::SqliteConnection as sqlx::Connection>::connect("sqlite::memory:")
            .await
            .map_err(Error::io_from)?;
        let raw_stream: SqliteRowStream<'_> =
            sqlx::query("SELECT 1 AS a, 'x' AS b").fetch(&mut conn);
        let mut lazy =
            SqliteQueryResult::new(ResultSchema::empty(), Arc::from([]), None, Some(raw_stream));
        let row = lazy.next().await?;
        let row = row.expect("expected row");
        assert_eq!(row.get_ref(0)?, ValueRef::I8(1));
        assert_eq!(row.get_ref(1)?, ValueRef::Str("x"));
        assert!(lazy.next().await?.is_none());
        drop(lazy);
        <sqlx::SqliteConnection as sqlx::Connection>::close(conn)
            .await
            .map_err(Error::io_from)?;
        Ok(())
    }

    #[tokio::test]
    async fn test_sqlite_row_view_typed_getters_nulls_and_fallbacks() {
        let mut conn = <sqlx::SqliteConnection as sqlx::Connection>::connect("sqlite::memory:")
            .await
            .expect("connect");
        sqlx::query("CREATE TABLE t (i INTEGER, r REAL, s TEXT, b BLOB, d NUMERIC)")
            .execute(&mut conn)
            .await
            .expect("create");
        sqlx::query(
            "INSERT INTO t VALUES \
             (1, 1.5, 'hello', X'6162', 1), \
             (NULL, NULL, NULL, NULL, NULL), \
             ('txt', 'notreal', X'6162', 11, 's')",
        )
        .execute(&mut conn)
        .await
        .expect("insert");

        let raw_stream: SqliteRowStream<'_> =
            sqlx::query("SELECT i, r, s, b, d FROM t").fetch(&mut conn);
        let mut res =
            SqliteQueryResult::new(ResultSchema::empty(), Arc::from([]), None, Some(raw_stream));

        verify_sqlite_row0(res.next().await.expect("next0").expect("row 0"));
        verify_sqlite_row1(res.next().await.expect("next1").expect("row 1"));
        verify_sqlite_row2(res.next().await.expect("next2").expect("row 2"));

        drop(res);
        <sqlx::SqliteConnection as sqlx::Connection>::close(conn)
            .await
            .expect("close");
    }

    fn verify_sqlite_row0(r0: &dyn Row) {
        assert!(!r0.is_null(0).expect("is_null"));
        assert!(r0.is_null(99).is_err());
        assert_eq!(r0.get_bool(0).expect("b"), Some(true));
        assert_eq!(r0.get_i32(0).expect("i32"), Some(1));
        assert_eq!(r0.get_i64(0).expect("i64"), Some(1));
        assert_eq!(
            r0.get_f32(1).expect("f32").map(f32::to_bits),
            Some(1.5f32.to_bits())
        );
        assert_eq!(
            r0.get_f64(1).expect("f64").map(f64::to_bits),
            Some(1.5f64.to_bits())
        );
        assert_eq!(r0.get_str(2).expect("str"), Some("hello"));
        assert_eq!(r0.get_bytes(3).expect("bytes"), Some(b"ab".as_slice()));
        assert_eq!(r0.get_bool(4).expect("db"), Some(true));
        assert_eq!(r0.get_i32(4).expect("di32"), Some(1));
        assert_eq!(r0.get_i64(4).expect("di64"), Some(1));
        assert_eq!(
            r0.get_f32(4).expect("df32").map(f32::to_bits),
            Some(1.0f32.to_bits())
        );
        assert_eq!(
            r0.get_f64(4).expect("df64").map(f64::to_bits),
            Some(1.0f64.to_bits())
        );
        assert!(r0.get_str(4).is_err());
        assert!(r0.get_bytes(4).is_err());
        assert!(r0.get_bool(99).is_err());
    }

    fn verify_sqlite_row1(r1: &dyn Row) {
        assert!(r1.is_null(0).expect("null"));
        assert_eq!(r1.get_bool(0).expect("b"), None);
        assert_eq!(r1.get_i32(0).expect("i32"), None);
        assert_eq!(r1.get_i64(0).expect("i64"), None);
        assert_eq!(r1.get_f32(1).expect("f32"), None);
        assert_eq!(r1.get_f64(1).expect("f64"), None);
        assert_eq!(r1.get_str(2).expect("str"), None);
        assert_eq!(r1.get_bytes(3).expect("bytes"), None);
        assert_eq!(r1.get_bool(4).expect("db"), None);
        assert_eq!(r1.get_i32(4).expect("di32"), None);
        assert_eq!(r1.get_i64(4).expect("di64"), None);
        assert_eq!(r1.get_f32(4).expect("df32"), None);
        assert_eq!(r1.get_f64(4).expect("df64"), None);
        assert_eq!(r1.get_str(4).expect("dstr"), None);
        assert_eq!(r1.get_bytes(4).expect("dbytes"), None);
    }

    fn verify_sqlite_row2(r2: &dyn Row) {
        assert!(r2.get_bool(0).is_err());
        assert!(r2.get_i32(0).is_err());
        assert!(r2.get_i64(0).is_err());
        assert!(r2.get_f32(1).is_err());
        assert!(r2.get_f64(1).is_err());
        assert!(r2.get_str(2).is_err());
        assert!(r2.get_bytes(3).is_err());
    }

    #[tokio::test]
    async fn test_decode_runtime_types() -> Result<()> {
        let mut conn = <sqlx::SqliteConnection as sqlx::Connection>::connect("sqlite::memory:")
            .await
            .map_err(Error::io_from)?;
        let row = sqlx::query("SELECT 1 AS flag, NULL AS missing")
            .fetch_one(&mut conn)
            .await
            .map_err(Error::io_from)?;
        let (schema, declared) = build_schema_and_declared(row.columns(), None);
        let view = SqliteRowView {
            row,
            schema,
            declared,
        };
        let decode = |idx, name| {
            view.decode_value(
                idx,
                SqliteDeclaredKind::Dynamic,
                name,
                view.row.try_get_raw(idx).unwrap(),
            )
        };
        assert_eq!(decode(0, "BOOLEAN")?, ValueRef::Bool(true));
        assert_eq!(decode(1, "NULL")?, ValueRef::Null);
        let error = decode(0, "UNKNOWN").unwrap_err();
        assert!(error.to_string().contains("flag"));
        Ok(())
    }
}
