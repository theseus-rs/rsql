use crate::chunk::{ChunkCursor, ColumnChunk};
use crate::columnar::{ColumnBatch, ColumnData, FromBatch};
use crate::error::{Error, Result};
use crate::row::{
    FromRow, Row, col_oob, slice_get_bool, slice_get_bytes, slice_get_f32, slice_get_f64,
    slice_get_i32, slice_get_i64, slice_get_str, slice_is_null,
};
use crate::schema::{ColumnInfo, ResultSchema};
use crate::value::{Value, ValueRef};
use pin_project_lite::pin_project;
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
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

/// Statically typed row extension of [`QueryResult`] eliminating `&dyn Row` vtable indirection on
/// concrete driver cursors while remaining uniformly implemented for [`BoxQueryResult`].
pub trait TypedQueryResult: QueryResult {
    /// Concrete row type yielded by [`QueryResultExt::next`] (`dyn Row + 'r` for [`BoxQueryResult`]).
    type Row<'r>: Row + ?Sized
    where
        Self: 'r;

    /// Returns a statically typed reference to the current row after [`QueryResult::poll_advance`]
    /// yielded `Ok(true)`.
    fn current_typed_row(&self) -> Option<&Self::Row<'_>>;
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

impl TypedQueryResult for BoxQueryResult<'_> {
    type Row<'r>
        = dyn Row + 'r
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&Self::Row<'_>> {
        self.as_ref().get_ref().current_row()
    }
}

/// Zero-allocation async ergonomic helpers for any [`TypedQueryResult`] (concrete or
/// [`BoxQueryResult`]).
pub trait QueryResultExt: TypedQueryResult + Unpin {
    /// Returns the slice of column descriptors from the shared [`ResultSchema`].
    fn columns(&self) -> &[ColumnInfo] {
        self.schema().columns()
    }

    /// Advances to and returns the next borrowed [`Row`], or `Ok(None)` when exhausted.
    ///
    /// Uses `std::future::poll_fn` internally — **zero heap allocation per row**, and yields a
    /// concrete `&Self::Row<'_>` (zero vtable dispatch) on typed drivers.
    fn next(&mut self) -> impl Future<Output = Result<Option<&Self::Row<'_>>>> + Send {
        async move {
            let has_row = std::future::poll_fn(|cx| Pin::new(&mut *self).poll_advance(cx)).await?;
            if has_row {
                Ok(self.current_typed_row())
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

    /// Consumes all remaining rows via [`FromBatch`] when the driver exposes columnar batches,
    /// transparently falling back to row-by-row [`FromRow`] for row-oriented drivers.
    fn fetch_all_batches_as<T>(&mut self) -> impl Future<Output = Result<Vec<T>>> + Send
    where
        T: for<'a> FromBatch<'a> + for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut items = Vec::new();
            let mut used_batches = false;
            while let Some(batch) = self.next_batch().await? {
                used_batches = true;
                T::extend_from_batch(batch, &mut items)?;
            }
            if !used_batches {
                while let Some(row) = self.next().await? {
                    items.push(T::from_row(row)?);
                }
            }
            Ok(items)
        }
    }

    /// Decodes the first row into `T`, returning an error if zero rows are returned.
    fn fetch_one_as<T>(&mut self) -> impl Future<Output = Result<T>> + Send
    where
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let row = self
                .next()
                .await?
                .ok_or_else(|| Error::decode("query returned no rows"))?;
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

impl<Q: TypedQueryResult + Unpin + ?Sized> QueryResultExt for Q {}

pin_project! {
    /// Streaming query result wrapper enforcing a maximum row limit with zero Future boxing.
    ///
    /// Preserves [`ColumnBatch`] fast-path forwarding for columnar drivers, slicing only the final
    /// partial batch when a batch crosses `limit`, and probes for 1 extra row/batch to set
    /// [`QueryResult::truncated`].
    #[derive(Debug)]
    pub struct LimitQueryResult<Q> {
        #[pin]
        inner: Q,
        row_index: usize,
        limit: usize,
        checked_truncation: bool,
        truncated: bool,
        active_batch_rows: usize,
        batch_active: bool,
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
            active_batch_rows: 0,
            batch_active: false,
        }
    }
}

impl<Q: QueryResult> ColumnBatch for LimitQueryResult<Q> {
    fn schema(&self) -> &Arc<ResultSchema> {
        self.inner.schema()
    }

    fn num_rows(&self) -> usize {
        self.active_batch_rows
    }

    fn column(&self, index: usize) -> Result<ColumnData<'_>> {
        let batch = self
            .inner
            .current_batch()
            .ok_or_else(|| Error::decode("no active batch"))?;
        batch
            .column(index)
            .map(|col| col.truncate(self.active_batch_rows))
    }
}

impl<Q: QueryResult> QueryResult for LimitQueryResult<Q> {
    fn schema(&self) -> &Arc<ResultSchema> {
        self.inner.schema()
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.project();
        *this.batch_active = false;
        *this.active_batch_rows = 0;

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
        if self.row_index == 0 || self.checked_truncation || self.batch_active {
            None
        } else {
            self.inner.current_row()
        }
    }

    fn poll_advance_batch(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let mut this = self.project();
        *this.batch_active = false;
        *this.active_batch_rows = 0;

        if *this.row_index >= *this.limit {
            if !*this.checked_truncation {
                loop {
                    match this.inner.as_mut().poll_advance_batch(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Ok(true)) => {
                            let raw_rows = this
                                .inner
                                .as_ref()
                                .current_batch()
                                .map_or(0, ColumnBatch::num_rows);
                            if raw_rows == 0 {
                                continue;
                            }
                            *this.checked_truncation = true;
                            *this.truncated = true;
                            break;
                        }
                        Poll::Ready(Ok(false)) => {
                            if *this.limit > 0 {
                                // Only finalize truncation when at least one batch was already
                                // served (so `limit == 0` on non-columnar drivers still probes on
                                // `next()`).
                                *this.checked_truncation = true;
                                *this.truncated = false;
                            }
                            break;
                        }
                        Poll::Ready(Err(err)) => {
                            *this.checked_truncation = true;
                            return Poll::Ready(Err(err));
                        }
                    }
                }
            }
            return Poll::Ready(Ok(false));
        }

        loop {
            match this.inner.as_mut().poll_advance_batch(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(false)) => return Poll::Ready(Ok(false)),
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(true)) => {
                    let raw_rows = this
                        .inner
                        .as_ref()
                        .current_batch()
                        .map_or(0, ColumnBatch::num_rows);
                    if raw_rows == 0 {
                        continue;
                    }
                    let remaining = *this.limit - *this.row_index;
                    if raw_rows > remaining {
                        *this.active_batch_rows = remaining;
                        *this.row_index = *this.limit;
                        *this.truncated = true;
                        *this.checked_truncation = true;
                    } else {
                        *this.active_batch_rows = raw_rows;
                        *this.row_index += raw_rows;
                    }
                    *this.batch_active = true;
                    return Poll::Ready(Ok(true));
                }
            }
        }
    }

    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        if !self.batch_active {
            return None;
        }
        let inner_batch = self.inner.current_batch()?;
        if self.active_batch_rows == inner_batch.num_rows() {
            Some(inner_batch)
        } else {
            Some(self as &dyn ColumnBatch)
        }
    }

    fn truncated(&self) -> bool {
        self.truncated || self.inner.truncated()
    }
}

impl<Q: TypedQueryResult> TypedQueryResult for LimitQueryResult<Q> {
    type Row<'r>
        = Q::Row<'r>
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&Self::Row<'_>> {
        if self.row_index == 0 || self.checked_truncation || self.batch_active {
            None
        } else {
            self.inner.current_typed_row()
        }
    }
}

#[derive(Clone, Debug)]
enum MemoryStorage {
    Rows(Vec<Vec<Value>>),
    Flat { values: Vec<Value>, width: usize },
}

impl MemoryStorage {
    #[inline]
    const fn row_count(&self) -> usize {
        match self {
            Self::Rows(rows) => rows.len(),
            Self::Flat { values, width } => match values.len().checked_div(*width) {
                Some(count) => count,
                None => 0,
            },
        }
    }

    #[inline]
    fn row_slice(&self, idx: usize) -> Option<&[Value]> {
        match self {
            Self::Rows(rows) => rows.get(idx).map(Vec::as_slice),
            Self::Flat { values, width } => {
                let start = idx.checked_mul(*width)?;
                let end = start.checked_add(*width)?;
                values.get(start..end)
            }
        }
    }
}

/// Active row cursor inside a [`MemoryQueryResult`] with zero per-row `Arc` cloning.
#[derive(Clone, Debug)]
pub struct MemoryRow {
    schema: Arc<ResultSchema>,
    storage: MemoryStorage,
    cursor: Option<usize>,
}

impl MemoryRow {
    #[inline]
    fn active_slice(&self) -> &[Value] {
        self.cursor
            .and_then(|idx| self.storage.row_slice(idx))
            .unwrap_or(&[])
    }
}

impl Row for MemoryRow {
    #[inline]
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    #[inline]
    fn len(&self) -> usize {
        self.active_slice().len()
    }

    #[inline]
    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.active_slice()
            .get(index)
            .map(Value::as_ref)
            .ok_or_else(|| col_oob(index))
    }

    #[inline]
    fn is_null(&self, index: usize) -> Result<bool> {
        slice_is_null(self.active_slice(), index)
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        slice_get_bool(self.active_slice(), index)
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        slice_get_i32(self.active_slice(), index)
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        slice_get_i64(self.active_slice(), index)
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        slice_get_f32(self.active_slice(), index)
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        slice_get_f64(self.active_slice(), index)
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        slice_get_str(self.active_slice(), index)
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        slice_get_bytes(self.active_slice(), index)
    }
}

/// In-memory query result sharing one `Arc<ResultSchema>` with zero per-row `Arc` clones.
///
/// Backed by either row-major `Vec<Vec<Value>>` (zero copy on [`Self::new`]) or a single
/// contiguous flat `Vec<Value>` buffer ([`Self::from_flat`]). For typed columnar in-memory results
/// with [`ColumnBatch`] support, use [`SingleChunkQueryResult::new`].
#[derive(Clone, Debug)]
pub struct MemoryQueryResult {
    inner: MemoryRow,
}

impl Default for MemoryQueryResult {
    fn default() -> Self {
        Self {
            inner: MemoryRow {
                schema: ResultSchema::empty(),
                storage: MemoryStorage::Rows(Vec::new()),
                cursor: None,
            },
        }
    }
}

impl MemoryQueryResult {
    /// Creates a new [`MemoryQueryResult`] from column names and row values without reallocating
    /// the outer vector or cloning `Arc<ResultSchema>` per row.
    #[must_use]
    pub fn new(columns: Vec<String>, rows: Vec<Vec<Value>>) -> Self {
        let schema = ResultSchema::from_names(columns);
        Self::with_schema(schema, rows)
    }

    /// Creates a new [`MemoryQueryResult`] with an existing shared [`ResultSchema`].
    #[must_use]
    pub const fn with_schema(schema: Arc<ResultSchema>, rows: Vec<Vec<Value>>) -> Self {
        Self {
            inner: MemoryRow {
                schema,
                storage: MemoryStorage::Rows(rows),
                cursor: None,
            },
        }
    }

    /// Creates a flat single-allocation [`MemoryQueryResult`] from a contiguous row-major
    /// `values` buffer whose length is a multiple of `schema.len()`.
    ///
    /// Note: when `schema` has zero columns (`schema.is_empty()`), `values` must be empty and the
    /// resulting cursor contains zero rows.
    ///
    /// # Errors
    /// Returns [`ErrorKind::Decode`](crate::ErrorKind::Decode) if `schema` is empty while `values`
    /// is non-empty, or if `values.len()` is not an exact multiple of `schema.len()`.
    pub fn from_flat(schema: Arc<ResultSchema>, values: Vec<Value>) -> Result<Self> {
        let width = schema.len();
        if width == 0 {
            if !values.is_empty() {
                return Err(Error::decode(
                    "flat values must be empty when schema has zero columns",
                ));
            }
        } else if !values.len().is_multiple_of(width) {
            return Err(Error::decode(format!(
                "flat values length {} is not a multiple of column count {width}",
                values.len()
            )));
        }
        Ok(Self {
            inner: MemoryRow {
                schema,
                storage: MemoryStorage::Flat { values, width },
                cursor: None,
            },
        })
    }
}

impl QueryResult for MemoryQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.inner.schema
    }

    fn poll_advance(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let row_count = self.inner.storage.row_count();
        let next_idx = match self.inner.cursor {
            None => 0,
            Some(idx) => idx + 1,
        };
        if next_idx < row_count {
            self.inner.cursor = Some(next_idx);
            Poll::Ready(Ok(true))
        } else {
            self.inner.cursor = Some(row_count);
            Poll::Ready(Ok(false))
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        let idx = self.inner.cursor?;
        (idx < self.inner.storage.row_count()).then_some(&self.inner as &dyn Row)
    }
}

impl TypedQueryResult for MemoryQueryResult {
    type Row<'r>
        = MemoryRow
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&Self::Row<'_>> {
        let idx = self.inner.cursor?;
        (idx < self.inner.storage.row_count()).then_some(&self.inner)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChunkCursorState {
    Unstarted,
    Row,
    Batch,
}

/// Streaming [`QueryResult`] receiving bounded [`ColumnChunk`]s from a worker thread or async
/// producer over a `tokio::sync::mpsc::Receiver`.
///
/// - Zero-copy concrete [`ChunkCursor`] row access within each chunk.
/// - Native Arrow-free [`ColumnBatch`] fast-path (`next_batch`).
/// - Optional chunk recycler channel (`with_recycler`) so consumed chunks are cleared and returned
///   to the producer thread for zero steady-state allocations.
/// - Dropping `ChannelQueryResult` closes the receiver immediately, signalling the producer thread
///   to abort and keeping peak RSS strictly bounded.
#[derive(Debug)]
pub struct ChannelQueryResult {
    schema: Arc<ResultSchema>,
    rx: mpsc::Receiver<Result<ColumnChunk>>,
    recycle_tx: Option<std_mpsc::SyncSender<ColumnChunk>>,
    active: Option<ChunkCursor>,
    state: ChunkCursorState,
    exhausted: bool,
}

impl ChannelQueryResult {
    /// Creates a new [`ChannelQueryResult`] from a schema and bounded chunk receiver.
    #[must_use]
    pub const fn new(schema: Arc<ResultSchema>, rx: mpsc::Receiver<Result<ColumnChunk>>) -> Self {
        Self {
            schema,
            rx,
            recycle_tx: None,
            active: None,
            state: ChunkCursorState::Unstarted,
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
            recycle_tx: None,
            active,
            state: ChunkCursorState::Unstarted,
            exhausted: false,
        }
    }

    /// Attaches a bounded chunk-recycler channel so consumed chunks are cleared and sent back to
    /// the producer for buffer reuse.
    #[must_use]
    pub fn with_recycler(mut self, recycle_tx: std_mpsc::SyncSender<ColumnChunk>) -> Self {
        self.recycle_tx = Some(recycle_tx);
        self
    }

    /// Returns a reference to the currently buffered [`ColumnChunk`], if any.
    ///
    /// Useful when pairing [`QueryResultExt::next_batch`] or synchronous chunk-level visitors.
    #[must_use]
    pub fn current_chunk(&self) -> Option<&ColumnChunk> {
        self.active.as_ref().map(ChunkCursor::chunk)
    }

    fn release_active(&mut self) {
        if let Some(cursor) = self.active.take()
            && let Some(tx) = &self.recycle_tx
        {
            let mut chunk = cursor.into_chunk();
            chunk.clear();
            drop(tx.try_send(chunk));
        }
        self.state = ChunkCursorState::Unstarted;
    }
}

impl Drop for ChannelQueryResult {
    fn drop(&mut self) {
        self.release_active();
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
                match this.state {
                    ChunkCursorState::Row => {
                        let next = cursor.row_index() + 1;
                        if next < cursor.chunk().row_count() {
                            cursor.set_row(next);
                            return Poll::Ready(Ok(true));
                        }
                    }
                    ChunkCursorState::Unstarted if cursor.chunk().row_count() > 0 => {
                        cursor.set_row(0);
                        this.state = ChunkCursorState::Row;
                        return Poll::Ready(Ok(true));
                    }
                    ChunkCursorState::Unstarted | ChunkCursorState::Batch => {}
                }
                this.release_active();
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
                        this.state = ChunkCursorState::Unstarted;
                    }
                }
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        if self.state != ChunkCursorState::Row {
            return None;
        }
        self.active.as_ref().map(|cursor| cursor as &dyn Row)
    }

    fn poll_advance_batch(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(cursor) = &this.active {
            match this.state {
                ChunkCursorState::Unstarted => {
                    this.state = ChunkCursorState::Batch;
                    return Poll::Ready(Ok(true));
                }
                ChunkCursorState::Row if cursor.row_index() + 1 < cursor.chunk().row_count() => {
                    return Poll::Ready(Err(Error::decode(
                        "cannot switch from row iteration to batch iteration mid-chunk",
                    )));
                }
                ChunkCursorState::Row | ChunkCursorState::Batch => {}
            }
        }
        this.release_active();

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
                        this.state = ChunkCursorState::Batch;
                        return Poll::Ready(Ok(true));
                    }
                }
            }
        }
    }

    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        if self.state != ChunkCursorState::Batch {
            return None;
        }
        self.active
            .as_ref()
            .map(|cursor| cursor.chunk() as &dyn ColumnBatch)
    }
}

impl TypedQueryResult for ChannelQueryResult {
    type Row<'r>
        = ChunkCursor
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&Self::Row<'_>> {
        if self.state != ChunkCursorState::Row {
            return None;
        }
        self.active.as_ref()
    }
}

/// Synchronous in-memory single-chunk [`QueryResult`] wrapping a [`ColumnChunk`].
#[derive(Debug)]
pub struct SingleChunkQueryResult {
    schema: Arc<ResultSchema>,
    cursor: Option<ChunkCursor>,
    recycle_tx: Option<std_mpsc::SyncSender<ColumnChunk>>,
    state: ChunkCursorState,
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
            recycle_tx: None,
            state: ChunkCursorState::Unstarted,
        }
    }

    /// Attaches a bounded chunk-recycler channel so the chunk buffer is cleared and returned to
    /// the producer on completion or drop.
    #[must_use]
    pub fn with_recycler(mut self, recycle_tx: std_mpsc::SyncSender<ColumnChunk>) -> Self {
        self.recycle_tx = Some(recycle_tx);
        self
    }

    /// Returns a direct reference to the underlying [`ColumnChunk`] without async polling.
    #[must_use]
    pub fn chunk(&self) -> Option<&ColumnChunk> {
        self.cursor.as_ref().map(ChunkCursor::chunk)
    }

    /// Synchronously visits every row in this single chunk via [`FromBatch`] without async
    /// polling overhead.
    ///
    /// # Errors
    /// Returns an error if decoding fails or `f` returns an error.
    pub fn visit_as<'a, T: FromBatch<'a>, F>(&'a self, f: F) -> Result<()>
    where
        F: FnMut(T) -> Result<()>,
    {
        if let Some(chunk) = self.chunk() {
            T::visit_batch(chunk, f)?;
        }
        Ok(())
    }

    fn release_cursor(&mut self) {
        if let Some(cursor) = self.cursor.take()
            && let Some(tx) = &self.recycle_tx
        {
            let mut chunk = cursor.into_chunk();
            chunk.clear();
            drop(tx.try_send(chunk));
        }
        self.state = ChunkCursorState::Unstarted;
    }
}

impl Drop for SingleChunkQueryResult {
    fn drop(&mut self) {
        self.release_cursor();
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
        match this.state {
            ChunkCursorState::Unstarted => {
                this.state = ChunkCursorState::Row;
                cursor.set_row(0);
                Poll::Ready(Ok(true))
            }
            ChunkCursorState::Row => {
                let next = cursor.row_index() + 1;
                if next < cursor.chunk().row_count() {
                    cursor.set_row(next);
                    Poll::Ready(Ok(true))
                } else {
                    this.release_cursor();
                    Poll::Ready(Ok(false))
                }
            }
            ChunkCursorState::Batch => {
                this.release_cursor();
                Poll::Ready(Ok(false))
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        if self.state != ChunkCursorState::Row {
            return None;
        }
        self.cursor.as_ref().map(|c| c as &dyn Row)
    }

    fn poll_advance_batch(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(cursor) = &this.cursor {
            match this.state {
                ChunkCursorState::Unstarted => {
                    this.state = ChunkCursorState::Batch;
                    return Poll::Ready(Ok(true));
                }
                ChunkCursorState::Row if cursor.row_index() + 1 < cursor.chunk().row_count() => {
                    return Poll::Ready(Err(Error::decode(
                        "cannot switch from row iteration to batch iteration mid-chunk",
                    )));
                }
                ChunkCursorState::Row | ChunkCursorState::Batch => {}
            }
        }
        this.release_cursor();
        Poll::Ready(Ok(false))
    }

    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        if self.state != ChunkCursorState::Batch {
            return None;
        }
        self.cursor.as_ref().map(|c| c.chunk() as &dyn ColumnBatch)
    }
}

impl TypedQueryResult for SingleChunkQueryResult {
    type Row<'r>
        = ChunkCursor
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&Self::Row<'_>> {
        if self.state != ChunkCursorState::Row {
            return None;
        }
        self.cursor.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::row::RowExt;
    use crate::value::ValueRef;

    #[tokio::test]
    async fn test_limited_memory_row_typed_access() -> Result<()> {
        let schema = ResultSchema::from_names(["flag", "id", "score", "total", "data", "note"]);
        let mem = MemoryQueryResult::from_flat(
            Arc::clone(&schema),
            vec![
                Value::Bool(true),
                Value::I32(42),
                Value::F32(1.5),
                Value::F64(2.5),
                Value::Bytes(vec![1, 2]),
                Value::Null,
            ],
        )?;
        let mut limited = LimitQueryResult::new(mem, 1);
        assert!(limited.next().await?.is_some());
        let row = limited.current_row().expect("active row");
        assert!(row.get_ref(schema.len()).is_err());
        assert_eq!(row.schema().len(), schema.len());
        assert!(row.get::<bool>(0)?);
        assert_eq!(row.get::<i32>(1)?, 42);
        assert_eq!(row.get::<f32>(2)?.to_bits(), 1.5f32.to_bits());
        assert_eq!(row.get::<f64>(3)?.to_bits(), 2.5f64.to_bits());
        assert_eq!(row.get::<&[u8]>(4)?, &[1, 2]);
        assert!(row.is_null(5)?);
        assert!(limited.next().await?.is_none());
        assert!(limited.current_row().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_limit_batch_pending_and_error() -> Result<()> {
        let schema = ResultSchema::from_names(["id"]);
        for limit in [0, 1] {
            let (tx, rx) = mpsc::channel(1);
            let mut limited =
                LimitQueryResult::new(ChannelQueryResult::new(Arc::clone(&schema), rx), limit);
            assert!(limited.current_batch().is_none());
            assert!(limited.column(0).is_err());
            let mut cx = Context::from_waker(std::task::Waker::noop());
            assert!(
                Pin::new(&mut limited)
                    .poll_advance_batch(&mut cx)
                    .is_pending()
            );
            tx.send(Err(Error::query("batch failed")))
                .await
                .expect("send error");
            drop(tx);
            assert!(limited.next_batch().await.is_err());
            assert!(limited.next_batch().await?.is_none());
            assert!(!limited.truncated());
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_single_chunk_mode_switch_preserves_unread_rows() -> Result<()> {
        let schema = ResultSchema::from_names(["id"]);
        let mut rows = SingleChunkQueryResult::new(make_chunk(&schema, &[1, 2]));
        assert_eq!(rows.fetch_one_as::<(i64,)>().await?, (1,));
        assert!(rows.next_batch().await.is_err());
        assert_eq!(rows.fetch_one_as::<(i64,)>().await?, (2,));
        assert!(rows.next_batch().await?.is_none());

        let mut batches = SingleChunkQueryResult::new(make_chunk(&schema, &[1, 2]));
        assert_eq!(batches.next_batch().await?.expect("batch").num_rows(), 2);
        assert!(batches.next().await?.is_none());
        assert!(batches.chunk().is_none());
        Ok(())
    }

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
        let (recycle_tx, recycle_rx) = std_mpsc::sync_channel(4);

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

        let mut res = ChannelQueryResult::new(schema, rx).with_recycler(recycle_tx);
        let rows: Vec<(i64, String)> = res.fetch_all_as().await?;
        assert_eq!(
            rows,
            vec![
                (1, "Alice".to_string()),
                (2, "Bob".to_string()),
                (3, "Cara".to_string()),
            ]
        );
        drop(res);
        // Both chunks were recycled and cleared.
        let r1 = recycle_rx.try_recv().expect("recycled chunk 1");
        assert_eq!(r1.row_count(), 0);
        let r2 = recycle_rx.try_recv().expect("recycled chunk 2");
        assert_eq!(r2.row_count(), 0);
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
        assert!(empty.current_typed_row().is_none());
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
        let mem = MemoryQueryResult::new(vec!["id".to_string()], vec![vec![Value::I64(1)]]);
        let mut under = LimitQueryResult::new(mem, 5);
        assert!(under.current_row().is_none());
        assert!(under.current_typed_row().is_none());
        assert_eq!(under.columns().len(), 1);
        assert_eq!(under.fetch_all_as::<(i64,)>().await?, vec![(1,)]);
        assert!(!under.truncated());

        let mem = MemoryQueryResult::new(
            vec!["id".to_string()],
            vec![vec![Value::I64(1)], vec![Value::I64(2)]],
        );
        let mut exact = LimitQueryResult::new(mem, 2);
        assert_eq!(exact.fetch_all_as::<(i64,)>().await?, vec![(1,), (2,)]);
        assert!(!exact.truncated());
        assert!(exact.current_row().is_none());
        assert!(exact.next().await?.is_none());

        let mem = MemoryQueryResult::new(vec!["id".to_string()], vec![vec![Value::I64(1)]]);
        let mut zero = LimitQueryResult::new(mem, 0);
        assert!(zero.next().await?.is_none());
        assert!(zero.truncated());
        assert!(zero.current_row().is_none());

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
        assert!(res.current_typed_row().is_none());
        assert_eq!(res.columns().len(), 1);
        let rows: Vec<(i64,)> = res.fetch_all_as().await?;
        assert_eq!(rows, vec![(1,), (2,), (3,), (4,)]);
        assert!(res.next().await?.is_none());
        producer.await.expect("producer");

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

        let mut empty = SingleChunkQueryResult::new(make_chunk(&schema, &[]));
        assert_eq!(empty.columns().len(), 1);
        assert!(empty.current_row().is_none());
        assert!(empty.current_typed_row().is_none());
        assert!(empty.current_batch().is_none());
        assert!(empty.next().await?.is_none());
        assert!(empty.next_batch().await?.is_none());
        empty.visit_as::<(i64,), _>(|_| Err(Error::query("unexpected row")))?;

        let mut rows_res = SingleChunkQueryResult::new(make_chunk(&schema, &[7, 8]));
        assert!(rows_res.current_row().is_none());
        assert_eq!(rows_res.fetch_all_as::<(i64,)>().await?, vec![(7,), (8,)]);
        assert!(rows_res.next().await?.is_none());

        let single = SingleChunkQueryResult::new(make_chunk(&schema, &[9, 10]));
        assert!(single.current_batch().is_none());
        let mut boxed: BoxQueryResult<'_> = Box::pin(single);
        let batch = boxed.next_batch().await?.expect("single batch");
        assert_eq!(batch.num_rows(), 2);
        assert!(boxed.current_batch().is_some());
        assert!(boxed.next_batch().await?.is_none());

        let sync_chunk = SingleChunkQueryResult::new(make_chunk(&schema, &[11, 12, 13]));
        let mut collected = Vec::new();
        sync_chunk.visit_as::<(i64,), _>(|(id,)| {
            collected.push(id);
            Ok(())
        })?;
        assert_eq!(collected, vec![11, 12, 13]);
        let err = sync_chunk.visit_as::<(i64,), _>(|_| Err(Error::query("stop")));
        assert!(err.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_limit_query_result_batch_forwarding_and_truncation() -> Result<()> {
        let schema = ResultSchema::from_names(["id"]);

        // Batch crosses limit (3 + 3 = 6 rows, limit = 5 -> batch 1 has 3, batch 2 sliced to 2)
        let (tx, rx) = mpsc::channel(4);
        tx.send(Ok(make_chunk(&schema, &[1, 2, 3])))
            .await
            .expect("send 1");
        tx.send(Ok(make_chunk(&schema, &[4, 5, 6])))
            .await
            .expect("send 2");
        drop(tx);

        let mut limited =
            LimitQueryResult::new(ChannelQueryResult::new(Arc::clone(&schema), rx), 5);
        let b1 = limited.next_batch().await?.expect("b1");
        assert_eq!(b1.num_rows(), 3);
        assert_eq!(b1.column(0)?.as_i64_slice(), Some(&[1, 2, 3][..]));

        let b2 = limited.next_batch().await?.expect("b2");
        assert!(Arc::ptr_eq(b2.schema(), &schema));
        assert_eq!(b2.num_rows(), 2);
        assert_eq!(b2.column(0)?.as_i64_slice(), Some(&[4, 5][..]));
        assert!(limited.next_batch().await?.is_none());
        assert!(limited.truncated());

        // Exact limit across 2 batches (2 + 2 = 4, limit = 4 -> not truncated)
        let (tx, rx) = mpsc::channel(4);
        tx.send(Ok(make_chunk(&schema, &[1, 2])))
            .await
            .expect("send 1");
        tx.send(Ok(make_chunk(&schema, &[3, 4])))
            .await
            .expect("send 2");
        drop(tx);
        let mut exact = LimitQueryResult::new(ChannelQueryResult::new(Arc::clone(&schema), rx), 4);
        let rows: Vec<(i64,)> = exact.fetch_all_batches_as().await?;
        assert_eq!(rows, vec![(1,), (2,), (3,), (4,)]);
        assert!(!exact.truncated());

        // Exact batch boundary with extra batch after (2 + 2 = 4, limit = 2 -> truncated)
        let (tx, rx) = mpsc::channel(4);
        tx.send(Ok(make_chunk(&schema, &[1, 2])))
            .await
            .expect("send 1");
        tx.send(Ok(make_chunk(&schema, &[3, 4])))
            .await
            .expect("send 2");
        drop(tx);
        let mut boundary =
            LimitQueryResult::new(ChannelQueryResult::new(Arc::clone(&schema), rx), 2);
        let rows: Vec<(i64,)> = boundary.fetch_all_batches_as().await?;
        assert_eq!(rows, vec![(1,), (2,)]);
        assert!(boundary.truncated());

        // limit == 0 on columnar stream detects truncation
        let single = SingleChunkQueryResult::new(make_chunk(&schema, &[1]));
        let mut zero_col = LimitQueryResult::new(single, 0);
        assert!(zero_col.next_batch().await?.is_none());
        assert!(zero_col.truncated());

        // limit == 0 on non-columnar MemoryQueryResult falls back cleanly after next_batch() probe
        let mem = MemoryQueryResult::new(vec!["id".to_string()], vec![vec![Value::I64(1)]]);
        let mut zero_mem = LimitQueryResult::new(mem, 0);
        assert!(zero_mem.next_batch().await?.is_none());
        assert!(zero_mem.next().await?.is_none());
        assert!(zero_mem.truncated());
        Ok(())
    }

    #[tokio::test]
    async fn test_memory_query_result_from_flat() -> Result<()> {
        let schema = ResultSchema::from_names(["id", "name"]);
        let mut flat = MemoryQueryResult::from_flat(
            Arc::clone(&schema),
            vec![
                Value::I64(1),
                Value::String("Alice".to_string()),
                Value::I64(2),
                Value::String("Bob".to_string()),
            ],
        )?;
        let rows: Vec<(i64, String)> = flat.fetch_all_batches_as().await?;
        assert_eq!(rows, vec![(1, "Alice".to_string()), (2, "Bob".to_string())]);

        assert!(MemoryQueryResult::from_flat(schema, vec![Value::I64(1)]).is_err());
        assert!(MemoryQueryResult::from_flat(ResultSchema::empty(), vec![Value::I64(1)]).is_err());
        let mut empty_flat = MemoryQueryResult::from_flat(ResultSchema::empty(), Vec::new())?;
        assert!(empty_flat.next().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_limit_trailing_empty_batch_and_channel_cursor_states() -> Result<()> {
        let schema = ResultSchema::from_names(["id"]);

        // Trailing 0-row batch after exact limit must NOT set truncated = true
        let (tx, rx) = mpsc::channel(4);
        tx.send(Ok(make_chunk(&schema, &[1, 2]))).await.expect("1");
        tx.send(Ok(make_chunk(&schema, &[]))).await.expect("empty");
        drop(tx);
        let mut exact_with_empty =
            LimitQueryResult::new(ChannelQueryResult::new(Arc::clone(&schema), rx), 2);
        let rows: Vec<(i64,)> = exact_with_empty.fetch_all_batches_as().await?;
        assert_eq!(rows, vec![(1,), (2,)]);
        assert!(!exact_with_empty.truncated());

        // Trailing 0-row batch followed by non-empty batch MUST set truncated = true
        let (tx, rx) = mpsc::channel(4);
        tx.send(Ok(make_chunk(&schema, &[1, 2]))).await.expect("1");
        tx.send(Ok(make_chunk(&schema, &[]))).await.expect("empty");
        tx.send(Ok(make_chunk(&schema, &[3]))).await.expect("3");
        drop(tx);
        let mut trunc_after_empty =
            LimitQueryResult::new(ChannelQueryResult::new(Arc::clone(&schema), rx), 2);
        let rows: Vec<(i64,)> = trunc_after_empty.fetch_all_batches_as().await?;
        assert_eq!(rows, vec![(1,), (2,)]);
        assert!(trunc_after_empty.truncated());

        // ChannelQueryResult::with_initial must return current_batch() == None before advance,
        // and switching next_batch() -> next() must NOT duplicate the first chunk's rows.
        let (tx, rx) = mpsc::channel(4);
        tx.send(Ok(make_chunk(&schema, &[3, 4]))).await.expect("2");
        drop(tx);
        let mut ch = ChannelQueryResult::with_initial_chunk(
            Arc::clone(&schema),
            Some(make_chunk(&schema, &[1, 2])),
            rx,
        );
        assert!(ch.current_batch().is_none());
        assert!(ch.current_row().is_none());
        assert_eq!(ch.current_chunk().expect("initial").row_count(), 2);
        let b1 = ch.next_batch().await?.expect("batch 1");
        assert_eq!(b1.num_rows(), 2);
        let r3 = ch.next().await?.expect("row 3");
        assert_eq!(r3.get::<i64>(0)?, 3);
        assert_eq!(ch.current_row().expect("active").get_i64(0)?, Some(3));
        // Switching from mid-chunk row iteration to next_batch() errors instead of silently dropping row 4
        assert!(matches!(
            ch.next_batch().await.map_err(Error::into_kind),
            Err(crate::ErrorKind::Decode(_))
        ));
        Ok(())
    }

    #[derive(Debug)]
    struct EmptyBatches {
        schema: Arc<ResultSchema>,
        remaining: usize,
    }

    impl QueryResult for EmptyBatches {
        fn schema(&self) -> &Arc<ResultSchema> {
            &self.schema
        }

        fn poll_advance(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<bool>> {
            Poll::Ready(Ok(false))
        }

        fn current_row(&self) -> Option<&dyn Row> {
            None
        }

        fn poll_advance_batch(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Result<bool>> {
            let available = self.remaining > 0;
            self.remaining = self.remaining.saturating_sub(1);
            Poll::Ready(Ok(available))
        }
    }

    #[tokio::test]
    async fn test_limit_skips_missing_batches_before_and_after_limit() -> Result<()> {
        for limit in [0, 1] {
            let batches: BoxQueryResult<'_> = Box::pin(EmptyBatches {
                schema: ResultSchema::empty(),
                remaining: 2,
            });
            assert!(batches.schema().is_empty());
            assert!(batches.current_row().is_none());
            let mut limited = LimitQueryResult::new(batches, limit);
            assert!(limited.next_batch().await?.is_none());
            assert!(!limited.truncated());
            assert!(limited.next().await?.is_none());
            assert!(limited.current_row().is_none());
        }
        Ok(())
    }
}
