use crate::convert::{cql_format_fallback, cql_to_value_ref};
use futures_util::Stream;
use rsql_driver::Error::{Decode, IoError};
use rsql_driver::{QueryResult, Result, ResultSchema, Row, ValueRef};
use scylla::client::pager::TypedRowStream;
use scylla::value::Row as ScyllaNativeRow;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

/// Active `ScyllaDB` row borrowing `Text`, `Ascii`, and `Blob` cells zero-copy directly from
/// `scylla::value::Row`.
#[derive(Debug)]
pub(crate) struct ScyllaRow {
    schema: Arc<ResultSchema>,
    row: ScyllaNativeRow,
    /// Sparse storage populated ONLY for rare cells requiring a formatted string (e.g. `Inet`,
    /// `Duration`, or out-of-range temporal/decimal/varint). Remains completely empty (zero
    /// allocations) for standard scalar/text/blob rows.
    fallbacks: Vec<Option<String>>,
}

impl ScyllaRow {
    pub(crate) fn new(schema: Arc<ResultSchema>, row: ScyllaNativeRow) -> Self {
        let mut fallbacks: Vec<Option<String>> = Vec::new();
        for (idx, cell) in row.columns.iter().enumerate() {
            if let Some(value) = cell
                && let Some(formatted) = cql_format_fallback(value)
            {
                if fallbacks.is_empty() {
                    fallbacks.resize_with(row.columns.len(), || None);
                }
                if let Some(slot) = fallbacks.get_mut(idx) {
                    *slot = Some(formatted);
                }
            }
        }
        Self {
            schema,
            row,
            fallbacks,
        }
    }
}

impl Row for ScyllaRow {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn len(&self) -> usize {
        self.row.columns.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let cell = self
            .row
            .columns
            .get(index)
            .ok_or_else(|| Decode(format!("column index {index} out of bounds")))?;
        let Some(value) = cell else {
            return Ok(ValueRef::Null);
        };
        let fallback = self.fallbacks.get(index).and_then(Option::as_deref);
        Ok(cql_to_value_ref(value, fallback))
    }
}

/// True streaming `ScyllaDB` query result polling `QueryPager::rows_stream::<scylla::value::Row>()`
/// one row at a time with zero upfront buffering.
pub struct ScyllaQueryResult {
    schema: Arc<ResultSchema>,
    stream: TypedRowStream<ScyllaNativeRow>,
    current: Option<ScyllaRow>,
    done: bool,
}

impl std::fmt::Debug for ScyllaQueryResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScyllaQueryResult")
            .field("schema", &self.schema)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl ScyllaQueryResult {
    pub(crate) const fn new(
        schema: Arc<ResultSchema>,
        stream: TypedRowStream<ScyllaNativeRow>,
    ) -> Self {
        Self {
            schema,
            stream,
            current: None,
            done: false,
        }
    }
}

impl QueryResult for ScyllaQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(Ok(false));
        }

        match Pin::new(&mut this.stream).poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(None) => {
                this.current = None;
                this.done = true;
                Poll::Ready(Ok(false))
            }
            Poll::Ready(Some(Err(error))) => {
                this.current = None;
                this.done = true;
                Poll::Ready(Err(IoError(error.to_string())))
            }
            Poll::Ready(Some(Ok(row))) => {
                this.current = Some(ScyllaRow::new(Arc::clone(&this.schema), row));
                Poll::Ready(Ok(true))
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.current.as_ref().map(|row| row as &dyn Row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::RowExt;
    use scylla::value::{CqlDuration, CqlValue};

    #[test]
    fn test_zero_copy_scylla_row() -> Result<()> {
        let schema = ResultSchema::from_names(["id", "name", "blob", "inet", "dur", "empty"]);
        let native_row = ScyllaNativeRow {
            columns: vec![
                Some(CqlValue::Int(42)),
                Some(CqlValue::Text("Alice".to_string())),
                Some(CqlValue::Blob(vec![0xca, 0xfe])),
                Some(CqlValue::Inet(std::net::IpAddr::V4(
                    std::net::Ipv4Addr::LOCALHOST,
                ))),
                Some(CqlValue::Duration(CqlDuration {
                    months: 1,
                    days: 2,
                    nanoseconds: 3,
                })),
                None,
            ],
        };
        let row = ScyllaRow::new(schema, native_row);
        assert_eq!(row.get::<i32>(0)?, 42);
        assert_eq!(row.get::<&str>(1)?, "Alice");
        assert_eq!(row.get::<&[u8]>(2)?, &[0xca, 0xfe]);
        assert_eq!(row.get::<&str>(3)?, "127.0.0.1");
        assert_eq!(row.get::<&str>(4)?, "months=1, days=2, nanoseconds=3");
        assert_eq!(row.get_ref(5)?, ValueRef::Null);
        Ok(())
    }

    #[test]
    fn test_standard_row_has_zero_fallback_allocations() {
        let schema = ResultSchema::from_names(["id", "name", "blob"]);
        let native_row = ScyllaNativeRow {
            columns: vec![
                Some(CqlValue::BigInt(7)),
                Some(CqlValue::Text("Bob".to_string())),
                Some(CqlValue::Blob(vec![1, 2, 3])),
            ],
        };
        let row = ScyllaRow::new(schema, native_row);
        assert_eq!(row.fallbacks.capacity(), 0);
        assert_eq!(row.schema().len(), 3);
        assert_eq!(row.len(), 3);
        assert!(row.get_ref(99).is_err());
        assert!(format!("{row:?}").contains("ScyllaRow"));
    }

    #[test]
    fn test_multiple_fallback_columns_in_row() -> Result<()> {
        let schema = ResultSchema::from_names(["ip1", "ip2", "dur"]);
        let native_row = ScyllaNativeRow {
            columns: vec![
                Some(CqlValue::Inet(std::net::IpAddr::V6(
                    std::net::Ipv6Addr::LOCALHOST,
                ))),
                Some(CqlValue::Inet(std::net::IpAddr::V4(
                    std::net::Ipv4Addr::LOCALHOST,
                ))),
                Some(CqlValue::Duration(CqlDuration {
                    months: 0,
                    days: 5,
                    nanoseconds: 10,
                })),
            ],
        };
        let row = ScyllaRow::new(schema, native_row);
        assert_eq!(row.get::<&str>(0)?, "::1");
        assert_eq!(row.get::<&str>(1)?, "127.0.0.1");
        assert_eq!(row.get::<&str>(2)?, "months=0, days=5, nanoseconds=10");
        Ok(())
    }
}
