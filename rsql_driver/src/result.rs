use crate::chunk::{ChunkCursor, ColumnChunk};
use crate::columnar::ColumnBatch;
use crate::error::{Error, Result};
use crate::row::{FromRow, OwnedRow, Row};
use crate::schema::{ColumnInfo, ResultSchema};
use crate::value::Value;
use pin_project_lite::pin_project;
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::sync::mpsc;

/// Streaming lending cursor over query results with zero per-row `Future` boxing.
///
/// Drivers advance their underlying network stream, database cursor, or columnar chunk inside
/// [`QueryResult::poll_advance`] and expose the current row via [`QueryResult::current_row`].
/// Columnar/analytical drivers additionally override [`QueryResult::poll_advance_batch`] and
/// [`QueryResult::current_batch`] to expose Arrow-free [`ColumnBatch`] slices directly.
pub trait QueryResult: Debug + Send {
    /// Returns the shared column schema for this result set.
    fn schema(&self) -> &Arc<ResultSchema>;

    /// Advances the cursor to the next row.
    ///
    /// Returns `Poll::Ready(Ok(true))` when a new row is ready in [`Self::current_row`],
    /// `Poll::Ready(Ok(false))` when the stream is exhausted, or `Poll::Ready(Err(e))` on error.
    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>>;

    /// Returns a zero-copy borrowed view of the current row after [`Self::poll_advance`] yielded
    /// `Ok(true)`.
    fn current_row(&self) -> Option<&dyn Row>;

    /// Advances the cursor to the next columnar batch (optional fast-path for columnar drivers).
    fn poll_advance_batch(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let _ = cx;
        Poll::Ready(Ok(false))
    }

    /// Returns the active [`ColumnBatch`] after [`Self::poll_advance_batch`] yielded `Ok(true)`.
    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        None
    }

    /// Returns `true` if additional rows existed beyond a configured row limit.
    fn truncated(&self) -> bool {
        false
    }
}

/// Dyn-erased, pinned streaming query result borrowing the connection for `'a`.
pub type BoxQueryResult<'a> = Pin<Box<dyn QueryResult + 'a>>;

impl QueryResult for BoxQueryResult<'_> {
    fn schema(&self) -> &Arc<ResultSchema> {
        self.as_ref().get_ref().schema()
    }

    fn poll_advance(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        self.as_mut().get_mut().as_mut().poll_advance(cx)
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.as_ref().get_ref().current_row()
    }

    fn poll_advance_batch(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        self.as_mut().get_mut().as_mut().poll_advance_batch(cx)
    }

    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        self.as_ref().get_ref().current_batch()
    }

    fn truncated(&self) -> bool {
        self.as_ref().get_ref().truncated()
    }
}

/// Zero-allocation async ergonomic helpers for any [`QueryResult`] (`BoxQueryResult` or concrete).
pub trait QueryResultExt: QueryResult + Unpin {
    /// Returns the slice of column descriptors from the shared [`ResultSchema`].
    fn columns(&self) -> &[ColumnInfo] {
        self.schema().columns()
    }

    /// Advances to and returns the next borrowed [`Row`], or `Ok(None)` when exhausted.
    ///
    /// Uses `std::future::poll_fn` internally — **zero heap allocation per row**, even through
    /// `BoxQueryResult`.
    fn next(&mut self) -> impl Future<Output = Result<Option<&dyn Row>>> + Send {
        async move {
            let has_row = std::future::poll_fn(|cx| Pin::new(&mut *self).poll_advance(cx)).await?;
            if has_row {
                Ok(self.current_row())
            } else {
                Ok(None)
            }
        }
    }

    /// Advances to and returns the next [`ColumnBatch`], or `Ok(None)` if exhausted or unsupported.
    fn next_batch(&mut self) -> impl Future<Output = Result<Option<&dyn ColumnBatch>>> + Send {
        async move {
            let has_batch =
                std::future::poll_fn(|cx| Pin::new(&mut *self).poll_advance_batch(cx)).await?;
            if has_batch {
                Ok(self.current_batch())
            } else {
                Ok(None)
            }
        }
    }

    /// Consumes all remaining rows and decodes each into `T` via [`FromRow`].
    fn fetch_all_as<T>(&mut self) -> impl Future<Output = Result<Vec<T>>> + Send
    where
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut items = Vec::new();
            while let Some(row) = self.next().await? {
                items.push(T::from_row(row)?);
            }
            Ok(items)
        }
    }

    /// Decodes the first row into `T`, returning [`Error::Decode`] if zero rows are returned.
    fn fetch_one_as<T>(&mut self) -> impl Future<Output = Result<T>> + Send
    where
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let row = self
                .next()
                .await?
                .ok_or_else(|| Error::Decode("query returned no rows".to_string()))?;
            T::from_row(row)
        }
    }

    /// Decodes the first row into `Some(T)`, or `Ok(None)` if zero rows are returned.
    fn fetch_optional_as<T>(&mut self) -> impl Future<Output = Result<Option<T>>> + Send
    where
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            match self.next().await? {
                Some(row) => T::from_row(row).map(Some),
                None => Ok(None),
            }
        }
    }

    /// Materializes all remaining rows into `Vec<Vec<Value>>`.
    fn collect_values(&mut self) -> impl Future<Output = Result<Vec<Vec<Value>>>> + Send {
        async move {
            let mut rows = Vec::new();
            while let Some(row) = self.next().await? {
                rows.push(row.to_owned_values()?);
            }
            Ok(rows)
        }
    }
}

impl<Q: QueryResult + Unpin + ?Sized> QueryResultExt for Q {}

pin_project! {
    /// Streaming query result wrapper enforcing a maximum row limit with zero Future boxing.
    ///
    /// Stops pulling from the inner stream immediately after probing for 1 extra row to set
    /// [`QueryResult::truncated`].
    #[derive(Debug)]
    pub struct LimitQueryResult<Q> {
        #[pin]
        inner: Q,
        row_index: usize,
        limit: usize,
        checked_truncation: bool,
        truncated: bool,
    }
}

impl<Q> LimitQueryResult<Q> {
    /// Creates a new [`LimitQueryResult`] wrapping `inner` and returning at most `limit` rows.
    #[must_use]
    pub const fn new(inner: Q, limit: usize) -> Self {
        Self {
            inner,
            row_index: 0,
            limit,
            checked_truncation: false,
            truncated: false,
        }
    }
}

impl<Q: QueryResult> QueryResult for LimitQueryResult<Q> {
    fn schema(&self) -> &Arc<ResultSchema> {
        self.inner.schema()
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.project();
        if *this.row_index >= *this.limit {
            if !*this.checked_truncation {
                match this.inner.poll_advance(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Ok(has_more)) => {
                        *this.checked_truncation = true;
                        *this.truncated = has_more;
                    }
                    Poll::Ready(Err(err)) => {
                        *this.checked_truncation = true;
                        return Poll::Ready(Err(err));
                    }
                }
            }
            return Poll::Ready(Ok(false));
        }

        match this.inner.poll_advance(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(true)) => {
                *this.row_index += 1;
                Poll::Ready(Ok(true))
            }
            Poll::Ready(Ok(false)) => Poll::Ready(Ok(false)),
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        if self.row_index == 0 || self.checked_truncation {
            None
        } else {
            self.inner.current_row()
        }
    }

    fn truncated(&self) -> bool {
        self.truncated || self.inner.truncated()
    }
}

/// In-memory query result backed by [`OwnedRow`]s and a shared [`ResultSchema`].
#[derive(Clone, Debug)]
pub struct MemoryQueryResult {
    schema: Arc<ResultSchema>,
    rows: Vec<OwnedRow>,
    cursor: Option<usize>,
}

impl Default for MemoryQueryResult {
    fn default() -> Self {
        Self {
            schema: ResultSchema::empty(),
            rows: Vec::new(),
            cursor: None,
        }
    }
}

impl MemoryQueryResult {
    /// Creates a new [`MemoryQueryResult`] from column names and row values.
    #[must_use]
    pub fn new(columns: Vec<String>, rows: Vec<Vec<Value>>) -> Self {
        let schema = ResultSchema::from_names(columns);
        Self::with_schema(schema, rows)
    }

    /// Creates a new [`MemoryQueryResult`] with an existing shared [`ResultSchema`].
    #[must_use]
    pub fn with_schema(schema: Arc<ResultSchema>, rows: Vec<Vec<Value>>) -> Self {
        let owned_rows = rows
            .into_iter()
            .map(|values| OwnedRow::new(Arc::clone(&schema), values))
            .collect();
        Self {
            schema,
            rows: owned_rows,
            cursor: None,
        }
    }
}

impl QueryResult for MemoryQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let next_idx = match self.cursor {
            None => 0,
            Some(idx) => idx + 1,
        };
        if next_idx < self.rows.len() {
            self.cursor = Some(next_idx);
            Poll::Ready(Ok(true))
        } else {
            self.cursor = Some(self.rows.len());
            Poll::Ready(Ok(false))
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        let idx = self.cursor?;
        self.rows.get(idx).map(|row| row as &dyn Row)
    }
}

/// Streaming [`QueryResult`] receiving bounded [`ColumnChunk`]s from a worker thread or async
/// producer over a `tokio::sync::mpsc::Receiver`.
///
/// - Zero-copy row access within each chunk (`ChunkCursor`).
/// - Native Arrow-free [`ColumnBatch`] fast-path (`next_batch`).
/// - Dropping `ChannelQueryResult` closes the receiver immediately, signalling the producer thread
///   to abort and keeping peak RSS strictly bounded.
#[derive(Debug)]
pub struct ChannelQueryResult {
    schema: Arc<ResultSchema>,
    rx: mpsc::Receiver<Result<ColumnChunk>>,
    active: Option<ChunkCursor>,
    started_row_in_chunk: bool,
    exhausted: bool,
}

impl ChannelQueryResult {
    /// Creates a new [`ChannelQueryResult`] from a schema and bounded chunk receiver.
    #[must_use]
    pub const fn new(schema: Arc<ResultSchema>, rx: mpsc::Receiver<Result<ColumnChunk>>) -> Self {
        Self {
            schema,
            rx,
            active: None,
            started_row_in_chunk: false,
            exhausted: false,
        }
    }

    /// Creates a [`ChannelQueryResult`] seeded with an already-received initial chunk (saves a
    /// round-trip for small single-chunk queries).
    #[must_use]
    pub fn with_initial_chunk(
        schema: Arc<ResultSchema>,
        initial: Option<ColumnChunk>,
        rx: mpsc::Receiver<Result<ColumnChunk>>,
    ) -> Self {
        let active = initial.filter(|c| c.row_count() > 0).map(ChunkCursor::new);
        Self {
            schema,
            rx,
            active,
            started_row_in_chunk: false,
            exhausted: false,
        }
    }
}

impl QueryResult for ChannelQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        loop {
            if let Some(cursor) = &mut this.active {
                if this.started_row_in_chunk {
                    let next = cursor.row_index() + 1;
                    if next < cursor.chunk().row_count() {
                        cursor.set_row(next);
                        return Poll::Ready(Ok(true));
                    }
                } else if cursor.chunk().row_count() > 0 {
                    cursor.set_row(0);
                    this.started_row_in_chunk = true;
                    return Poll::Ready(Ok(true));
                }
                this.active = None;
                this.started_row_in_chunk = false;
            }

            if this.exhausted {
                return Poll::Ready(Ok(false));
            }

            match this.rx.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    this.exhausted = true;
                    return Poll::Ready(Ok(false));
                }
                Poll::Ready(Some(Err(err))) => {
                    this.exhausted = true;
                    return Poll::Ready(Err(err));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    if chunk.row_count() > 0 {
                        this.active = Some(ChunkCursor::new(chunk));
                        this.started_row_in_chunk = false;
                    }
                }
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        if !self.started_row_in_chunk {
            return None;
        }
        self.active.as_ref().map(|cursor| cursor as &dyn Row)
    }

    fn poll_advance_batch(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        // If we have an unconsumed initial chunk, yield it immediately.
        if this.active.is_some() && !this.started_row_in_chunk {
            this.started_row_in_chunk = true;
            return Poll::Ready(Ok(true));
        }
        this.active = None;
        this.started_row_in_chunk = false;

        if this.exhausted {
            return Poll::Ready(Ok(false));
        }

        loop {
            match this.rx.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    this.exhausted = true;
                    return Poll::Ready(Ok(false));
                }
                Poll::Ready(Some(Err(err))) => {
                    this.exhausted = true;
                    return Poll::Ready(Err(err));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    if chunk.row_count() > 0 {
                        this.active = Some(ChunkCursor::new(chunk));
                        this.started_row_in_chunk = true;
                        return Poll::Ready(Ok(true));
                    }
                }
            }
        }
    }

    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        self.active
            .as_ref()
            .map(|cursor| cursor.chunk() as &dyn ColumnBatch)
    }
}

/// Synchronous in-memory single-chunk [`QueryResult`] wrapping a [`ColumnChunk`].
#[derive(Debug)]
pub struct SingleChunkQueryResult {
    schema: Arc<ResultSchema>,
    cursor: Option<ChunkCursor>,
    started: bool,
}

impl SingleChunkQueryResult {
    /// Creates a [`SingleChunkQueryResult`] from a [`ColumnChunk`].
    #[must_use]
    pub fn new(chunk: ColumnChunk) -> Self {
        let schema = Arc::clone(chunk.schema());
        let cursor = if chunk.row_count() == 0 {
            None
        } else {
            Some(ChunkCursor::new(chunk))
        };
        Self {
            schema,
            cursor,
            started: false,
        }
    }
}

impl QueryResult for SingleChunkQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        let Some(cursor) = &mut this.cursor else {
            return Poll::Ready(Ok(false));
        };
        if !this.started {
            this.started = true;
            cursor.set_row(0);
            return Poll::Ready(Ok(true));
        }
        let next = cursor.row_index() + 1;
        if next < cursor.chunk().row_count() {
            cursor.set_row(next);
            Poll::Ready(Ok(true))
        } else {
            this.cursor = None;
            Poll::Ready(Ok(false))
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        if !self.started {
            return None;
        }
        self.cursor.as_ref().map(|c| c as &dyn Row)
    }

    fn poll_advance_batch(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if !this.started && this.cursor.is_some() {
            this.started = true;
            Poll::Ready(Ok(true))
        } else {
            this.cursor = None;
            Poll::Ready(Ok(false))
        }
    }

    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        if !self.started {
            return None;
        }
        self.cursor.as_ref().map(|c| c.chunk() as &dyn ColumnBatch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::row::RowExt;
    use crate::value::ValueRef;

    #[tokio::test]
    async fn test_memory_and_limit_query_result() -> Result<()> {
        let mem = MemoryQueryResult::new(
            vec!["id".to_string()],
            vec![
                vec![Value::I64(1)],
                vec![Value::I64(2)],
                vec![Value::I64(3)],
            ],
        );
        let mut limited = LimitQueryResult::new(mem, 2);
        let mut ids = Vec::new();
        while let Some(row) = limited.next().await? {
            ids.push(row.get::<i64>(0)?);
        }
        assert_eq!(ids, vec![1, 2]);
        assert!(limited.truncated());
        Ok(())
    }

    #[tokio::test]
    async fn test_channel_query_result_streaming_and_batch() -> Result<()> {
        let schema = ResultSchema::from_names(["id", "name"]);
        let (tx, rx) = mpsc::channel(2);

        let mut c1 = ColumnChunk::with_capacity(Arc::clone(&schema), 2);
        c1.push_cell(0, ValueRef::I64(1));
        c1.push_cell(1, ValueRef::Str("Alice"));
        c1.finish_row();
        c1.push_cell(0, ValueRef::I64(2));
        c1.push_cell(1, ValueRef::Str("Bob"));
        c1.finish_row();

        let mut c2 = ColumnChunk::with_capacity(Arc::clone(&schema), 1);
        c2.push_cell(0, ValueRef::I64(3));
        c2.push_cell(1, ValueRef::Str("Cara"));
        c2.finish_row();

        tx.send(Ok(c1)).await.expect("send c1");
        tx.send(Ok(c2)).await.expect("send c2");
        drop(tx);

        let mut res = ChannelQueryResult::new(schema, rx);
        let rows: Vec<(i64, String)> = res.fetch_all_as().await?;
        assert_eq!(
            rows,
            vec![
                (1, "Alice".to_string()),
                (2, "Bob".to_string()),
                (3, "Cara".to_string()),
            ]
        );
        Ok(())
    }

    fn make_chunk(schema: &Arc<ResultSchema>, ids: &[i64]) -> ColumnChunk {
        let mut chunk = ColumnChunk::with_capacity(Arc::clone(schema), ids.len());
        for &id in ids {
            chunk.push_cell(0, ValueRef::I64(id));
            chunk.finish_row();
        }
        chunk
    }

    #[tokio::test]
    async fn test_memory_query_result_ext_and_box_delegation() -> Result<()> {
        let mut empty = MemoryQueryResult::default();
        assert_eq!(empty.columns().len(), 0);
        assert!(empty.current_row().is_none());
        assert!(empty.current_batch().is_none());
        assert!(!empty.truncated());
        assert!(empty.next_batch().await?.is_none());
        assert!(empty.fetch_optional_as::<(i64,)>().await?.is_none());
        assert!(empty.fetch_one_as::<(i64,)>().await.is_err());

        let mem = MemoryQueryResult::new(
            vec!["id".to_string()],
            vec![vec![Value::I64(10)], vec![Value::I64(20)]],
        );
        let mut boxed: BoxQueryResult<'_> = Box::pin(mem);
        assert_eq!(boxed.columns().len(), 1);
        assert!(!boxed.truncated());
        assert!(boxed.current_row().is_none());
        assert!(boxed.current_batch().is_none());
        assert!(boxed.next_batch().await?.is_none());
        assert_eq!(boxed.fetch_one_as::<(i64,)>().await?, (10,));
        assert_eq!(boxed.fetch_optional_as::<(i64,)>().await?, Some((20,)));
        assert!(boxed.next().await?.is_none());

        let mut mem2 = MemoryQueryResult::new(
            vec!["id".to_string()],
            vec![vec![Value::I64(1)], vec![Value::I64(2)]],
        );
        assert_eq!(
            mem2.collect_values().await?,
            vec![vec![Value::I64(1)], vec![Value::I64(2)]]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_limit_query_result_edge_cases_and_errors() -> Result<()> {
        // Under limit
        let mem = MemoryQueryResult::new(vec!["id".to_string()], vec![vec![Value::I64(1)]]);
        let mut under = LimitQueryResult::new(mem, 5);
        assert!(under.current_row().is_none());
        assert_eq!(under.columns().len(), 1);
        assert_eq!(under.fetch_all_as::<(i64,)>().await?, vec![(1,)]);
        assert!(!under.truncated());

        // Exact limit
        let mem = MemoryQueryResult::new(
            vec!["id".to_string()],
            vec![vec![Value::I64(1)], vec![Value::I64(2)]],
        );
        let mut exact = LimitQueryResult::new(mem, 2);
        assert_eq!(exact.fetch_all_as::<(i64,)>().await?, vec![(1,), (2,)]);
        assert!(!exact.truncated());
        assert!(exact.current_row().is_none());
        // Polling again after checked_truncation stays false
        assert!(exact.next().await?.is_none());

        // Zero limit with rows -> truncated
        let mem = MemoryQueryResult::new(vec!["id".to_string()], vec![vec![Value::I64(1)]]);
        let mut zero = LimitQueryResult::new(mem, 0);
        assert!(zero.next().await?.is_none());
        assert!(zero.truncated());
        assert!(zero.current_row().is_none());

        // Error propagation during normal advance and during truncation probe
        let schema = ResultSchema::from_names(["id"]);
        let (tx, rx) = mpsc::channel(2);
        tx.send(Err(Error::query("boom"))).await.expect("send err");
        drop(tx);
        let mut lim_err =
            LimitQueryResult::new(ChannelQueryResult::new(Arc::clone(&schema), rx), 2);
        assert!(lim_err.next().await.is_err());

        let (tx, rx) = mpsc::channel(2);
        tx.send(Ok(make_chunk(&schema, &[1]))).await.expect("send");
        tx.send(Err(Error::query("probe boom")))
            .await
            .expect("send err");
        drop(tx);
        let mut lim_probe_err =
            LimitQueryResult::new(ChannelQueryResult::new(Arc::clone(&schema), rx), 1);
        assert_eq!(lim_probe_err.fetch_one_as::<(i64,)>().await?, (1,));
        assert!(lim_probe_err.next().await.is_err());

        // Pending propagation during both normal advance and truncation probe
        let (tx, rx) = mpsc::channel(2);
        let schema_clone = Arc::clone(&schema);
        let producer = tokio::spawn(async move {
            tokio::task::yield_now().await;
            tx.send(Ok(make_chunk(&schema_clone, &[10])))
                .await
                .expect("send 1");
            tokio::task::yield_now().await;
            tx.send(Ok(make_chunk(&schema_clone, &[20])))
                .await
                .expect("send 2");
        });
        let mut lim_pending = LimitQueryResult::new(ChannelQueryResult::new(schema, rx), 1);
        assert_eq!(lim_pending.fetch_all_as::<(i64,)>().await?, vec![(10,)]);
        assert!(lim_pending.truncated());
        producer.await.expect("producer");
        Ok(())
    }

    #[tokio::test]
    async fn test_channel_query_result_initial_batch_pending_and_error() -> Result<()> {
        let schema = ResultSchema::from_names(["id"]);
        let initial = make_chunk(&schema, &[1, 2]);
        let (tx, rx) = mpsc::channel(4);
        let schema_clone = Arc::clone(&schema);
        let producer = tokio::spawn(async move {
            tokio::task::yield_now().await;
            let empty_chunk = make_chunk(&schema_clone, &[]);
            tx.send(Ok(empty_chunk)).await.expect("send empty");
            tx.send(Ok(make_chunk(&schema_clone, &[3, 4])))
                .await
                .expect("send c2");
        });

        let mut res =
            ChannelQueryResult::with_initial_chunk(Arc::clone(&schema), Some(initial), rx);
        assert!(res.current_row().is_none());
        assert_eq!(res.columns().len(), 1);
        let rows: Vec<(i64,)> = res.fetch_all_as().await?;
        assert_eq!(rows, vec![(1,), (2,), (3,), (4,)]);
        // Polling after exhausted
        assert!(res.next().await?.is_none());
        producer.await.expect("producer");

        // Batch mode with initial chunk, empty skipped chunk, pending, and error
        let (tx, rx) = mpsc::channel(4);
        let schema_clone = Arc::clone(&schema);
        let producer = tokio::spawn(async move {
            tokio::task::yield_now().await;
            tx.send(Ok(make_chunk(&schema_clone, &[])))
                .await
                .expect("empty");
            tx.send(Ok(make_chunk(&schema_clone, &[20])))
                .await
                .expect("batch2");
            tx.send(Err(Error::query("batch err"))).await.expect("err");
        });

        let mut batch_res = ChannelQueryResult::with_initial_chunk(
            Arc::clone(&schema),
            Some(make_chunk(&schema, &[10])),
            rx,
        );
        let b1 = batch_res.next_batch().await?.expect("batch 1");
        assert_eq!(b1.num_rows(), 1);
        let b2 = batch_res.next_batch().await?.expect("batch 2");
        assert_eq!(b2.num_rows(), 1);
        assert!(batch_res.next_batch().await.is_err());
        assert!(batch_res.next_batch().await?.is_none());
        producer.await.expect("producer");

        // Batch mode clean exhaustion (Poll::Ready(None))
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let mut empty_batch = ChannelQueryResult::new(schema, rx);
        assert!(empty_batch.next_batch().await?.is_none());
        assert!(empty_batch.next_batch().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_single_chunk_query_result_rows_and_batches() -> Result<()> {
        let schema = ResultSchema::from_names(["id"]);

        // Empty chunk
        let mut empty = SingleChunkQueryResult::new(make_chunk(&schema, &[]));
        assert_eq!(empty.columns().len(), 1);
        assert!(empty.current_row().is_none());
        assert!(empty.current_batch().is_none());
        assert!(empty.next().await?.is_none());
        assert!(empty.next_batch().await?.is_none());

        // Row iteration
        let mut rows_res = SingleChunkQueryResult::new(make_chunk(&schema, &[7, 8]));
        assert!(rows_res.current_row().is_none());
        assert_eq!(rows_res.fetch_all_as::<(i64,)>().await?, vec![(7,), (8,)]);
        assert!(rows_res.next().await?.is_none());

        // Batch iteration through BoxQueryResult
        let single = SingleChunkQueryResult::new(make_chunk(&schema, &[9, 10]));
        assert!(single.current_batch().is_none());
        let mut boxed: BoxQueryResult<'_> = Box::pin(single);
        let batch = boxed.next_batch().await?.expect("single batch");
        assert_eq!(batch.num_rows(), 2);
        assert!(boxed.current_batch().is_some());
        assert!(boxed.next_batch().await?.is_none());
        Ok(())
    }
}
