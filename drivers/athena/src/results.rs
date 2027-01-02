use crate::convert::{ColumnKind, decode_owned, decode_value_ref};
use aws_sdk_athena::Client;
use aws_sdk_athena::types::Row as AthenaSdkRow;
use rsql_driver::{
    Error, QueryResult, Result, ResultSchema, Row, TypedQueryResult, Value, ValueRef,
};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

/// Active Amazon Athena row supporting zero-copy scalar borrowing and lazy owned caching for
/// `varbinary` cells.
#[derive(Debug)]
pub struct AthenaRow {
    schema: Arc<ResultSchema>,
    column_kinds: Arc<[ColumnKind]>,
    row: AthenaSdkRow,
    extras: OnceLock<Vec<OnceLock<Option<Value>>>>,
}

impl AthenaRow {
    const fn new(
        schema: Arc<ResultSchema>,
        column_kinds: Arc<[ColumnKind]>,
        row: AthenaSdkRow,
    ) -> Self {
        Self {
            schema,
            column_kinds,
            row,
            extras: OnceLock::new(),
        }
    }

    fn replace_row(&mut self, row: AthenaSdkRow) {
        self.row = row;
        if let Some(slots) = self.extras.get_mut() {
            for slot in slots {
                drop(slot.take());
            }
        }
    }
}

impl Row for AthenaRow {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn len(&self) -> usize {
        self.column_kinds.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let Some(&kind) = self.column_kinds.get(index) else {
            return Err(Error::decode(format!("column index {index} out of bounds")));
        };
        if let Some(slots) = self.extras.get()
            && let Some(slot) = slots.get(index)
            && let Some(cached) = slot.get()
        {
            return Ok(cached.as_ref().map_or(ValueRef::Null, Value::as_ref));
        }
        let Some(datum) = self.row.data().get(index) else {
            return Ok(ValueRef::Null);
        };
        let Some(text) = datum.var_char_value() else {
            return Ok(ValueRef::Null);
        };
        if kind.needs_owned_cache() {
            let owned = decode_owned(kind, text)?;
            let slots = self.extras.get_or_init(|| {
                let mut vec = Vec::with_capacity(self.column_kinds.len());
                vec.resize_with(self.column_kinds.len(), OnceLock::new);
                vec
            });
            let slot = slots
                .get(index)
                .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))?;
            let stored = slot.get_or_init(|| Some(owned));
            return Ok(stored.as_ref().map_or(ValueRef::Null, Value::as_ref));
        }
        decode_value_ref(kind, text)
    }
}

type PageFuture = Pin<Box<dyn Future<Output = Result<(Vec<AthenaSdkRow>, Option<String>)>> + Send>>;

const MAX_RESULT_PAGES: usize = 100_000;
const MAX_CONSECUTIVE_EMPTY_PAGES: usize = 16;

/// Streaming Amazon Athena query result fetching subsequent `GetQueryResults` pages lazily via
/// `next_token`.
pub struct AthenaQueryResult {
    schema: Arc<ResultSchema>,
    column_kinds: Arc<[ColumnKind]>,
    client: Client,
    query_execution_id: String,
    pending_rows: VecDeque<AthenaSdkRow>,
    next_token: Option<String>,
    seen_tokens: std::collections::HashSet<String>,
    pages_fetched: usize,
    consecutive_empty_pages: usize,
    in_flight: Option<PageFuture>,
    current: Option<AthenaRow>,
    done: bool,
}

impl std::fmt::Debug for AthenaQueryResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AthenaQueryResult")
            .field("schema", &self.schema)
            .field("pending_rows", &self.pending_rows.len())
            .field("has_next_token", &self.next_token.is_some())
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl AthenaQueryResult {
    pub(crate) fn new(
        schema: Arc<ResultSchema>,
        column_kinds: Vec<ColumnKind>,
        client: Client,
        query_execution_id: String,
        initial_rows: Vec<AthenaSdkRow>,
        next_token: Option<String>,
    ) -> Self {
        let initial_token = next_token.filter(|token| !token.is_empty());
        let mut seen_tokens = std::collections::HashSet::new();
        if let Some(token) = &initial_token {
            seen_tokens.insert(token.clone());
        }
        Self {
            schema,
            column_kinds: Arc::from(column_kinds),
            client,
            query_execution_id,
            pending_rows: VecDeque::from(initial_rows),
            next_token: initial_token,
            seen_tokens,
            pages_fetched: 0,
            consecutive_empty_pages: 0,
            in_flight: None,
            current: None,
            done: false,
        }
    }
}

impl QueryResult for AthenaQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(Ok(false));
        }

        loop {
            if let Some(row) = this.pending_rows.pop_front() {
                if let Some(current) = this.current.as_mut() {
                    current.replace_row(row);
                } else {
                    this.current = Some(AthenaRow::new(
                        Arc::clone(&this.schema),
                        Arc::clone(&this.column_kinds),
                        row,
                    ));
                }
                return Poll::Ready(Ok(true));
            }

            let fut = if let Some(fut) = this.in_flight.as_mut() {
                fut
            } else {
                let Some(token) = this.next_token.take().filter(|token| !token.is_empty()) else {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Ok(false));
                };
                this.pages_fetched += 1;
                if this.pages_fetched > MAX_RESULT_PAGES {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Err(Error::io(format!(
                        "Athena result pagination exceeded maximum page limit ({MAX_RESULT_PAGES})"
                    ))));
                }
                let client = this.client.clone();
                let exec_id = this.query_execution_id.clone();
                this.in_flight.insert(Box::pin(async move {
                    let output = client
                        .get_query_results()
                        .query_execution_id(exec_id)
                        .next_token(token)
                        .send()
                        .await
                        .map_err(|error| Error::io(format!("{error:?}")))?;
                    let rows = output.result_set.and_then(|rs| rs.rows).unwrap_or_default();
                    Ok((rows, output.next_token))
                }))
            };

            match fut.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => {
                    this.in_flight = None;
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Err(error));
                }
                Poll::Ready(Ok((rows, next_token))) => {
                    this.in_flight = None;
                    if rows.is_empty() {
                        this.consecutive_empty_pages += 1;
                        if this.consecutive_empty_pages > MAX_CONSECUTIVE_EMPTY_PAGES {
                            this.current = None;
                            this.done = true;
                            return Poll::Ready(Err(Error::io(
                                "Athena result pagination exceeded maximum consecutive empty pages"
                                    .to_string(),
                            )));
                        }
                    } else {
                        this.consecutive_empty_pages = 0;
                    }
                    let next = next_token.filter(|token| !token.is_empty());
                    if let Some(token) = &next
                        && !this.seen_tokens.insert(token.clone())
                    {
                        this.current = None;
                        this.done = true;
                        return Poll::Ready(Err(Error::io(
                            "Athena result pagination returned a repeated next_token".to_string(),
                        )));
                    }
                    this.next_token = next;
                    this.pending_rows = VecDeque::from(rows);
                }
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.current.as_ref().map(|row| row as &dyn Row)
    }
}

impl TypedQueryResult for AthenaQueryResult {
    type Row<'r>
        = AthenaRow
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&AthenaRow> {
        self.current.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_athena::types::Datum;
    use rsql_driver::{ColumnInfo, DataType, RowExt};

    #[test]
    fn test_athena_row_scalar_null_and_binary_cache() -> Result<()> {
        let schema = ResultSchema::new(vec![
            ColumnInfo::with_type("id", DataType::I64, "bigint", None),
            ColumnInfo::with_type("payload", DataType::Bytes, "varbinary", None),
            ColumnInfo::with_type("opt", DataType::Str, "varchar", None),
        ]);
        let kinds = Arc::from(vec![
            ColumnKind::BigInt,
            ColumnKind::VarBinary,
            ColumnKind::VarChar,
        ]);
        let sdk_row = AthenaSdkRow::builder()
            .data(Datum::builder().var_char_value("7").build())
            .data(Datum::builder().var_char_value("de ad").build())
            .data(Datum::builder().build())
            .build();
        let mut row = AthenaRow::new(schema, kinds, sdk_row);
        assert_eq!(row.schema().len(), 3);
        assert_eq!(row.len(), 3);
        assert_eq!(row.get::<i64>(0)?, 7);
        assert_eq!(row.get_ref(1)?.into_owned(), Value::Bytes(vec![0xde, 0xad]));
        // Cache hit on second read
        assert_eq!(row.get_ref(1)?.into_owned(), Value::Bytes(vec![0xde, 0xad]));
        assert_eq!(row.get_ref(2)?, ValueRef::Null);
        assert!(row.get_ref(99).is_err());

        let sdk_row2 = AthenaSdkRow::builder()
            .data(Datum::builder().var_char_value("8").build())
            .data(Datum::builder().var_char_value("be ef").build())
            .build();
        row.replace_row(sdk_row2);
        assert_eq!(row.get::<i64>(0)?, 8);
        assert_eq!(row.get_ref(1)?.into_owned(), Value::Bytes(vec![0xbe, 0xef]));
        assert_eq!(row.get_ref(2)?, ValueRef::Null);
        // A shorter cache must fail cleanly instead of indexing past the last slot.
        row.extras.get_mut().expect("populated cache").clear();
        assert!(row.get_ref(1).is_err());
        Ok(())
    }
}
