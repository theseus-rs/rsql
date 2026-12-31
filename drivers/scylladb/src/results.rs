use crate::convert::{cql_fallback_value, cql_try_direct_value_ref};
use futures_util::Stream;
use rsql_driver::{
    Error, QueryResult, Result, ResultSchema, Row, TypedQueryResult, Value, ValueRef,
};
use scylla::client::pager::TypedRowStream;
use scylla::value::Row as ScyllaNativeRow;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

/// Active `ScyllaDB` row borrowing `Text`, `Ascii`, and `Blob` cells zero-copy directly from
/// `scylla::value::Row`.
///
/// Complex collection/UDT/temporal-fallback cells are decoded lazily per column on first access
/// via [`OnceLock`], avoiding wasted allocations for unread columns.
#[derive(Debug)]
pub struct ScyllaRow {
    schema: Arc<ResultSchema>,
    row: ScyllaNativeRow,
    extras: OnceLock<Vec<OnceLock<Value>>>,
}

impl ScyllaRow {
    pub(crate) const fn new(schema: Arc<ResultSchema>, row: ScyllaNativeRow) -> Self {
        Self {
            schema,
            row,
            extras: OnceLock::new(),
        }
    }

    fn replace_row(&mut self, row: ScyllaNativeRow) {
        self.row = row;
        if let Some(slots) = self.extras.get_mut() {
            for slot in slots {
                drop(slot.take());
            }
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
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))?;
        let Some(value) = cell else {
            return Ok(ValueRef::Null);
        };
        if let Some(direct) = cql_try_direct_value_ref(value) {
            return Ok(direct);
        }
        let slots = self.extras.get_or_init(|| {
            let mut vec = Vec::with_capacity(self.row.columns.len());
            vec.resize_with(self.row.columns.len(), OnceLock::new);
            vec
        });
        let slot = slots
            .get(index)
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))?;
        let stored = slot.get_or_init(|| cql_fallback_value(value));
        Ok(stored.as_ref())
    }
}

/// True streaming `ScyllaDB` query result polling `QueryPager::rows_stream::<scylla::value::Row>()`
/// one row at a time with zero upfront buffering.
pub struct ScyllaQueryResult {
    schema: Arc<ResultSchema>,
    stream: Option<TypedRowStream<ScyllaNativeRow>>,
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
            stream: Some(stream),
            current: None,
            done: false,
        }
    }

    pub(crate) fn empty() -> Self {
        Self {
            schema: ResultSchema::empty(),
            stream: None,
            current: None,
            done: true,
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

        let Some(stream) = this.stream.as_mut() else {
            this.done = true;
            return Poll::Ready(Ok(false));
        };

        poll_row(stream, &this.schema, &mut this.current, &mut this.done, cx)
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.current.as_ref().map(|row| row as &dyn Row)
    }
}

fn poll_row<S>(
    stream: &mut S,
    schema: &Arc<ResultSchema>,
    current: &mut Option<ScyllaRow>,
    done: &mut bool,
    cx: &mut Context<'_>,
) -> Poll<Result<bool>>
where
    S: Stream<Item = std::result::Result<ScyllaNativeRow, scylla::errors::NextRowError>> + Unpin,
{
    if *done {
        return Poll::Ready(Ok(false));
    }

    match Pin::new(stream).poll_next(cx) {
        Poll::Pending => Poll::Pending,
        Poll::Ready(None) => {
            *current = None;
            *done = true;
            Poll::Ready(Ok(false))
        }
        Poll::Ready(Some(Err(error))) => {
            *current = None;
            *done = true;
            Poll::Ready(Err(crate::connection::map_next_row_error(&error)))
        }
        Poll::Ready(Some(Ok(row))) => {
            if let Some(active) = current {
                active.replace_row(row);
            } else {
                *current = Some(ScyllaRow::new(Arc::clone(schema), row));
            }
            Poll::Ready(Ok(true))
        }
    }
}

impl TypedQueryResult for ScyllaQueryResult {
    type Row<'r>
        = ScyllaRow
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&ScyllaRow> {
        self.current.as_ref()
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
        assert!(row.extras.get().is_none());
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
        let mut row = ScyllaRow::new(schema, native_row);
        assert_eq!(row.get::<&str>(0)?, "::1");
        assert_eq!(row.get::<&str>(1)?, "127.0.0.1");
        assert_eq!(row.get::<&str>(2)?, "months=0, days=5, nanoseconds=10");

        row.replace_row(ScyllaNativeRow {
            columns: vec![
                Some(CqlValue::Inet(std::net::IpAddr::V4(
                    std::net::Ipv4Addr::LOCALHOST,
                ))),
                None,
                None,
            ],
        });
        assert_eq!(row.get::<&str>(0)?, "127.0.0.1");
        assert_eq!(row.get_ref(1)?, ValueRef::Null);
        // A shorter cache must fail cleanly instead of indexing past the last slot.
        row.extras.get_mut().expect("populated cache").clear();
        assert!(row.get_ref(0).is_err());
        Ok(())
    }

    #[test]
    fn pending_and_failed_pages_preserve_cursor_semantics() {
        use scylla::errors::{NextPageError, NextRowError, RequestError};
        let schema = ResultSchema::from_names(["id"]);
        let mut current = Some(ScyllaRow::new(
            Arc::clone(&schema),
            ScyllaNativeRow {
                columns: vec![Some(CqlValue::Int(5))],
            },
        ));
        let mut done = false;
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(
            poll_row(
                &mut futures_util::stream::pending(),
                &schema,
                &mut current,
                &mut done,
                &mut cx
            )
            .is_pending()
        );
        assert!(current.is_some());
        assert!(!done);
        let error =
            NextRowError::NextPageError(NextPageError::RequestFailure(RequestError::EmptyPlan));
        let mut stream = futures_util::stream::iter([Err(error)]);
        assert!(matches!(
            poll_row(&mut stream, &schema, &mut current, &mut done, &mut cx),
            Poll::Ready(Err(_))
        ));
        assert!(current.is_none());
        assert!(done);
        assert!(matches!(
            poll_row(&mut stream, &schema, &mut current, &mut done, &mut cx),
            Poll::Ready(Ok(false))
        ));
    }
}
