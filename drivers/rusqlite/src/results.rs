use rsql_driver::{
    ChannelQueryResult, ChunkCursor, ColumnBatch, ColumnChunk, QueryResult, Result, ResultSchema,
    Row, SingleChunkQueryResult, TypedQueryResult,
};
use rusqlite::types::ValueRef as RusqliteValueRef;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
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
/// large scans stream bounded [`ColumnChunk`]s from the dedicated worker thread with chunk buffer
/// recycling and cancel immediately on drop.
#[derive(Debug)]
pub struct RusqliteQueryResult<'c> {
    inner: RusqliteQueryResultInner,
    _borrow: PhantomData<&'c mut crate::driver::Connection>,
}

impl RusqliteQueryResult<'_> {
    pub(crate) fn single(
        chunk: ColumnChunk,
        recycle_tx: std_mpsc::SyncSender<ColumnChunk>,
    ) -> Self {
        Self {
            inner: RusqliteQueryResultInner::Single(
                SingleChunkQueryResult::new(chunk).with_recycler(recycle_tx),
            ),
            _borrow: PhantomData,
        }
    }

    pub(crate) fn streaming(
        schema: Arc<ResultSchema>,
        initial: ColumnChunk,
        rx: mpsc::Receiver<Result<ColumnChunk>>,
        recycle_tx: std_mpsc::SyncSender<ColumnChunk>,
    ) -> Self {
        Self {
            inner: RusqliteQueryResultInner::Stream(
                ChannelQueryResult::with_initial_chunk(schema, Some(initial), rx)
                    .with_recycler(recycle_tx),
            ),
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

impl TypedQueryResult for RusqliteQueryResult<'_> {
    type Row<'r>
        = ChunkCursor
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&Self::Row<'_>> {
        match &self.inner {
            RusqliteQueryResultInner::Single(res) => res.current_typed_row(),
            RusqliteQueryResultInner::Stream(res) => res.current_typed_row(),
        }
    }
}

/// Decodes a `rusqlite::Row` directly into `chunk`'s packed column buffers without constructing
/// intermediate `ValueRef` enums or per-column bounds checks.
#[inline]
pub(crate) fn push_rusqlite_row(row: &rusqlite::Row<'_>, chunk: &mut ColumnChunk) -> Result<()> {
    for (col_idx, col) in chunk.columns_mut().iter_mut().enumerate() {
        match row
            .get_ref(col_idx)
            .map_err(crate::driver::map_rusqlite_error)?
        {
            RusqliteValueRef::Null => col.push_null(),
            RusqliteValueRef::Integer(value) => col.push_i64(value),
            RusqliteValueRef::Real(value) => col.push_f64(value),
            RusqliteValueRef::Text(bytes) => {
                let text = std::str::from_utf8(bytes)?;
                col.push_str(text);
            }
            RusqliteValueRef::Blob(bytes) => col.push_bytes(bytes),
        }
    }
    chunk.finish_row();
    Ok(())
}
