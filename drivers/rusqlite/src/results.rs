use rsql_driver::{
    ChannelQueryResult, ColumnBatch, ColumnChunk, QueryResult, Result, ResultSchema, Row,
    SingleChunkQueryResult, ValueRef,
};
use rusqlite::types::ValueRef as RusqliteValueRef;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::sync::mpsc;

#[derive(Debug)]
enum RusqliteQueryResultInner {
    Single(SingleChunkQueryResult),
    Stream(ChannelQueryResult),
}

/// Streaming query result for the `rusqlite` driver backed by packed [`ColumnChunk`]s.
///
/// Small queries complete in a single [`SingleChunkQueryResult`] with zero channel overhead;
/// large scans stream bounded [`ColumnChunk`]s from the dedicated worker thread and cancel
/// immediately on drop.
#[derive(Debug)]
pub struct RusqliteQueryResult<'c> {
    inner: RusqliteQueryResultInner,
    _borrow: PhantomData<&'c mut crate::driver::Connection>,
}

impl RusqliteQueryResult<'_> {
    pub(crate) fn single(chunk: ColumnChunk) -> Self {
        Self {
            inner: RusqliteQueryResultInner::Single(SingleChunkQueryResult::new(chunk)),
            _borrow: PhantomData,
        }
    }

    pub(crate) fn streaming(
        schema: Arc<ResultSchema>,
        initial: ColumnChunk,
        rx: mpsc::Receiver<Result<ColumnChunk>>,
    ) -> Self {
        Self {
            inner: RusqliteQueryResultInner::Stream(ChannelQueryResult::with_initial_chunk(
                schema,
                Some(initial),
                rx,
            )),
            _borrow: PhantomData,
        }
    }
}

impl QueryResult for RusqliteQueryResult<'_> {
    fn schema(&self) -> &Arc<ResultSchema> {
        match &self.inner {
            RusqliteQueryResultInner::Single(res) => res.schema(),
            RusqliteQueryResultInner::Stream(res) => res.schema(),
        }
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        match &mut self.get_mut().inner {
            RusqliteQueryResultInner::Single(res) => Pin::new(res).poll_advance(cx),
            RusqliteQueryResultInner::Stream(res) => Pin::new(res).poll_advance(cx),
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        match &self.inner {
            RusqliteQueryResultInner::Single(res) => res.current_row(),
            RusqliteQueryResultInner::Stream(res) => res.current_row(),
        }
    }

    fn poll_advance_batch(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        match &mut self.get_mut().inner {
            RusqliteQueryResultInner::Single(res) => Pin::new(res).poll_advance_batch(cx),
            RusqliteQueryResultInner::Stream(res) => Pin::new(res).poll_advance_batch(cx),
        }
    }

    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        match &self.inner {
            RusqliteQueryResultInner::Single(res) => res.current_batch(),
            RusqliteQueryResultInner::Stream(res) => res.current_batch(),
        }
    }
}

/// Decodes a `rusqlite::Row` zero-copy directly into `chunk`'s packed column buffers.
pub(crate) fn push_rusqlite_row(
    row: &rusqlite::Row<'_>,
    col_count: usize,
    chunk: &mut ColumnChunk,
) -> Result<()> {
    for col_idx in 0..col_count {
        let cell = match row
            .get_ref(col_idx)
            .map_err(crate::driver::map_rusqlite_error)?
        {
            RusqliteValueRef::Null => ValueRef::Null,
            RusqliteValueRef::Integer(value) => ValueRef::I64(value),
            RusqliteValueRef::Real(value) => ValueRef::F64(value),
            RusqliteValueRef::Text(bytes) => {
                let text = std::str::from_utf8(bytes)?;
                ValueRef::Str(text)
            }
            RusqliteValueRef::Blob(bytes) => ValueRef::Bytes(bytes),
        };
        chunk.push_cell(col_idx, cell);
    }
    chunk.finish_row();
    Ok(())
}
