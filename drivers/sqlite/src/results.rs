use futures_util::Stream;
use rsql_driver::Error::{IoError, UnsupportedColumnType};
use rsql_driver::{ColumnInfo, DataType, QueryResult, Result, ResultSchema, Row, ValueRef};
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

#[derive(Debug)]
struct SqliteRowView {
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

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let declared_kind = *self.declared.get(index).ok_or_else(|| {
            rsql_driver::Error::Decode(format!("column index {index} out of bounds"))
        })?;

        let raw = self
            .row
            .try_get_raw(index)
            .map_err(|error| IoError(error.to_string()))?;
        if raw.is_null() {
            return Ok(ValueRef::Null);
        }

        let runtime_type = raw.type_info();
        match runtime_type.name() {
            "NULL" => Ok(ValueRef::Null),
            "TEXT" | "DATE" | "TIME" | "DATETIME" => {
                let text = <&str as Decode<'_, Sqlite>>::decode(raw)
                    .map_err(|error| IoError(error.to_string()))?;
                Ok(ValueRef::Str(text))
            }
            "BLOB" => {
                let bytes = <&[u8] as Decode<'_, Sqlite>>::decode(raw)
                    .map_err(|error| IoError(error.to_string()))?;
                Ok(ValueRef::Bytes(bytes))
            }
            "INTEGER" => {
                let value = <i64 as Decode<'_, Sqlite>>::decode(raw)
                    .map_err(|error| IoError(error.to_string()))?;
                if declared_kind == SqliteDeclaredKind::Integer {
                    Ok(ValueRef::I64(value))
                } else {
                    Ok(narrow_sqlite_int(value))
                }
            }
            "REAL" => {
                let value = <f64 as Decode<'_, Sqlite>>::decode(raw)
                    .map_err(|error| IoError(error.to_string()))?;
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
                let value = <bool as Decode<'_, Sqlite>>::decode(raw)
                    .map_err(|error| IoError(error.to_string()))?;
                Ok(ValueRef::Bool(value))
            }
            other => {
                let col_name = self
                    .schema
                    .column(index)
                    .map_or_else(String::new, |c| c.name().to_string());
                Err(UnsupportedColumnType {
                    column_name: col_name,
                    column_type: other.to_string(),
                })
            }
        }
    }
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
        if self.declared.is_empty() && !row.columns().is_empty() {
            let (schema, declared) = build_schema_and_declared(row.columns(), None);
            self.schema = schema;
            self.declared = declared;
            self.active = None;
        }
        if let Some(view) = &mut self.active {
            view.row = row;
        } else {
            self.active = Some(SqliteRowView {
                row,
                schema: Arc::clone(&self.schema),
                declared: Arc::clone(&self.declared),
            });
        }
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
                Poll::Ready(Err(crate::driver::map_sqlx_error(&err)))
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
            .map_err(|e| IoError(e.to_string()))?;
        let raw_stream: SqliteRowStream<'_> =
            sqlx::query("SELECT 1 AS a, 'x' AS b").fetch(&mut conn);
        let mut lazy =
            SqliteQueryResult::new(ResultSchema::empty(), Arc::from([]), None, Some(raw_stream));
        let row = lazy.next().await?;
        assert!(row.is_some());
        if let Some(row) = row {
            assert_eq!(row.get_ref(0)?, ValueRef::I8(1));
            assert_eq!(row.get_ref(1)?, ValueRef::Str("x"));
        }
        assert!(lazy.next().await?.is_none());
        drop(lazy);
        <sqlx::SqliteConnection as sqlx::Connection>::close(conn)
            .await
            .map_err(|e| IoError(e.to_string()))?;
        Ok(())
    }
}
