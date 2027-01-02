use crate::Connection;
use crate::connection::{
    MethodCache, invoke_cached, invoke_resolved0, invoke_resolved1, jdbc_error, local_future,
};
use crate::jdbc_type::JdbcType;
use ristretto_vm::{VM, Value as JavaValue};
use rsql_driver::{
    BoxFuture, ChunkCursor, ColumnBatch, ColumnBuffer, ColumnChunk, ColumnInfo, DataType, Error,
    QueryResult, QueryResultExt, Result, ResultSchema, Row, TypedQueryResult, Value, ValueRef,
};
use std::fmt;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

/// Maximum number of rows decoded per streaming chunk.
const CHUNK_SIZE: usize = 256;
/// Initial buffer pre-allocation for the first chunk (avoids over-allocating 1-row OLTP queries).
const INITIAL_CHUNK_CAPACITY: usize = 32;

/// Pre-parsed decoder kind for a JDBC result column, resolved once from `ResultSetMetaData`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum JdbcColDecoder {
    Array,
    Uuid,
    Json,
    Bool,
    I8,
    I16,
    I32,
    SqliteInteger,
    I64,
    U64,
    F32,
    F64,
    Bytes,
    Decimal,
    Date,
    Time,
    DateTime,
    Str,
}

impl JdbcColDecoder {
    #[cfg(test)]
    fn from_code(code: i32, type_name: &str) -> Result<Self> {
        let column_type = JdbcType::try_from(code)?;
        Ok(Self::from_jdbc(column_type, type_name))
    }

    pub(crate) fn from_jdbc(column_type: JdbcType, type_name: &str) -> Self {
        if column_type == JdbcType::Array {
            return Self::Array;
        }
        if type_name.eq_ignore_ascii_case("uuid") {
            return Self::Uuid;
        }
        if type_name.eq_ignore_ascii_case("json") || type_name.eq_ignore_ascii_case("jsonb") {
            return Self::Json;
        }
        if type_name.eq_ignore_ascii_case("bit")
            || type_name.eq_ignore_ascii_case("varbit")
            || type_name.eq_ignore_ascii_case("timetz")
            || type_name.eq_ignore_ascii_case("timestamptz")
        {
            // rsql has no offset time type; retain the offset in the textual representation.
            return Self::Str;
        }
        match column_type {
            JdbcType::Bit | JdbcType::Boolean => Self::Bool,
            JdbcType::TinyInt => Self::I8,
            JdbcType::SmallInt => Self::I16,
            JdbcType::Integer => Self::I32,
            JdbcType::BigInt => Self::I64,
            JdbcType::Real => Self::F32,
            JdbcType::Float | JdbcType::Double => Self::F64,
            JdbcType::LongVarBinary | JdbcType::VarBinary | JdbcType::Binary | JdbcType::Blob => {
                Self::Bytes
            }
            JdbcType::Numeric | JdbcType::Decimal => Self::Decimal,
            JdbcType::Date => Self::Date,
            JdbcType::Time => Self::Time,
            JdbcType::Timestamp => Self::DateTime,
            _ => Self::Str,
        }
    }

    pub(crate) const fn getter_signature(self) -> &'static str {
        match self {
            Self::Array => "getArray(I)Ljava/sql/Array;",
            Self::Bool => "getBoolean(I)Z",
            Self::I8 | Self::I16 | Self::I32 => "getInt(I)I",
            Self::SqliteInteger | Self::I64 => "getLong(I)J",
            Self::F32 => "getFloat(I)F",
            Self::F64 => "getDouble(I)D",
            Self::Bytes => "getBytes(I)[B",
            Self::Uuid
            | Self::Json
            | Self::U64
            | Self::Decimal
            | Self::Date
            | Self::Time
            | Self::DateTime
            | Self::Str => "getString(I)Ljava/lang/String;",
        }
    }

    pub(crate) const fn data_type(self) -> DataType {
        match self {
            Self::Array => DataType::Array,
            Self::Uuid => DataType::Uuid,
            Self::Json => DataType::Unknown,
            Self::Bool => DataType::Bool,
            Self::I8 => DataType::I8,
            Self::I16 => DataType::I16,
            Self::I32 | Self::SqliteInteger => DataType::I32,
            Self::I64 => DataType::I64,
            Self::U64 => DataType::U64,
            Self::F32 => DataType::F32,
            Self::F64 => DataType::F64,
            Self::Bytes => DataType::Bytes,
            Self::Decimal => DataType::Decimal,
            Self::Date => DataType::Date,
            Self::Time => DataType::Time,
            Self::DateTime => DataType::DateTime,
            Self::Str => DataType::Str,
        }
    }
}

#[derive(Clone, Debug)]
struct ColumnPlan {
    index: i32,
    decoder: JdbcColDecoder,
    getter_class: Arc<str>,
    getter_sig: &'static str,
}

#[derive(Debug)]
struct ResultSetCursor {
    vm: Arc<VM>,
    method_cache: MethodCache,
    pending_close: Option<Arc<Mutex<Vec<JavaValue>>>>,
    result_set: JavaValue,
    close_target: JavaValue,
    schema: Arc<ResultSchema>,
    columns: Vec<ColumnPlan>,
    next_class: Arc<str>,
    was_null_class: Arc<str>,
    close_class: Arc<str>,
    chunks_fetched: usize,
    closed: bool,
}

impl ResultSetCursor {
    async fn was_null(&self) -> Result<bool> {
        invoke_resolved0(
            &self.vm,
            &self.was_null_class,
            "wasNull()Z",
            &self.result_set,
        )
        .await?
        .as_bool()
        .map_err(jdbc_error)
    }

    async fn close(&mut self) -> Result<()> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        invoke_resolved0(&self.vm, &self.close_class, "close()V", &self.close_target).await?;
        Ok(())
    }

    async fn read_cell_into(&self, col_idx: usize, chunk: &mut ColumnChunk) -> Result<()> {
        let Some(col) = self.columns.get(col_idx) else {
            return Err(jdbc_error("Column index out of bounds"));
        };
        let value = invoke_resolved1(
            &self.vm,
            &col.getter_class,
            col.getter_sig,
            &self.result_set,
            JavaValue::Int(col.index),
        )
        .await?;

        match col.decoder {
            JdbcColDecoder::Array => {
                if value.is_null() {
                    chunk.push_cell(col_idx, ValueRef::Null);
                } else {
                    let elements = Box::pin(read_array(
                        &self.vm,
                        &self.method_cache,
                        self.pending_close.as_ref().map(Arc::clone),
                        &value,
                    ))
                    .await?;
                    chunk.push_owned_cell(col_idx, Value::Array(elements));
                }
            }
            JdbcColDecoder::Bool
            | JdbcColDecoder::I8
            | JdbcColDecoder::I16
            | JdbcColDecoder::I32
            | JdbcColDecoder::SqliteInteger
            | JdbcColDecoder::I64
            | JdbcColDecoder::F32
            | JdbcColDecoder::F64 => {
                if self.was_null().await? {
                    chunk.push_cell(col_idx, ValueRef::Null);
                } else {
                    push_primitive_cell(col.decoder, col_idx, &value, chunk)?;
                }
            }
            JdbcColDecoder::Bytes => {
                if value.is_null() {
                    chunk.push_cell(col_idx, ValueRef::Null);
                } else {
                    push_bytes_cell(col_idx, &value, chunk)?;
                }
            }
            JdbcColDecoder::Uuid
            | JdbcColDecoder::Json
            | JdbcColDecoder::U64
            | JdbcColDecoder::Decimal
            | JdbcColDecoder::Date
            | JdbcColDecoder::Time
            | JdbcColDecoder::DateTime
            | JdbcColDecoder::Str => {
                if value.is_null() {
                    chunk.push_cell(col_idx, ValueRef::Null);
                } else {
                    let text = value.as_string().map_err(jdbc_error)?;
                    push_string_cell(col.decoder, col_idx, &text, chunk)?;
                }
            }
        }
        Ok(())
    }
}

fn push_primitive_cell(
    decoder: JdbcColDecoder,
    col_idx: usize,
    value: &JavaValue,
    chunk: &mut ColumnChunk,
) -> Result<()> {
    let cell = match decoder {
        JdbcColDecoder::Bool => ValueRef::Bool(value.as_bool().map_err(jdbc_error)?),
        JdbcColDecoder::I8 => {
            let v = value.as_i32().map_err(jdbc_error)?;
            i8::try_from(v).map_or(ValueRef::I32(v), ValueRef::I8)
        }
        JdbcColDecoder::I16 => {
            let v = value.as_i32().map_err(jdbc_error)?;
            i16::try_from(v).map_or(ValueRef::I32(v), ValueRef::I16)
        }
        JdbcColDecoder::I32 => ValueRef::I32(value.as_i32().map_err(jdbc_error)?),
        JdbcColDecoder::SqliteInteger => {
            let v = value.as_i64().map_err(jdbc_error)?;
            i32::try_from(v).map_or(ValueRef::I64(v), ValueRef::I32)
        }
        JdbcColDecoder::I64 => ValueRef::I64(value.as_i64().map_err(jdbc_error)?),
        JdbcColDecoder::F32 => ValueRef::F32(value.as_f32().map_err(jdbc_error)?),
        JdbcColDecoder::F64 => ValueRef::F64(value.as_f64().map_err(jdbc_error)?),
        _ => ValueRef::Null,
    };
    chunk.push_cell(col_idx, cell);
    Ok(())
}

fn push_bytes_cell(col_idx: usize, value: &JavaValue, chunk: &mut ColumnChunk) -> Result<()> {
    if let Some(ColumnBuffer::Bytes {
        data,
        offsets,
        nulls,
    }) = chunk.column_mut(col_idx)
    {
        if let Some(mask) = nulls {
            mask.push(true);
        }
        let raw = value.as_byte_vec_ref().map_err(jdbc_error)?;
        data.reserve(raw.len());
        data.extend(raw.iter().copied().map(i8::cast_unsigned));
        offsets.push(data.len());
    } else {
        let bytes: Vec<u8> = value
            .as_byte_vec_ref()
            .map_err(jdbc_error)?
            .iter()
            .copied()
            .map(i8::cast_unsigned)
            .collect();
        chunk.push_cell(col_idx, ValueRef::Bytes(&bytes));
    }
    Ok(())
}

fn push_string_cell(
    decoder: JdbcColDecoder,
    col_idx: usize,
    text: &str,
    chunk: &mut ColumnChunk,
) -> Result<()> {
    match decoder {
        JdbcColDecoder::Uuid => {
            chunk.push_cell(col_idx, ValueRef::Uuid(text.parse().map_err(jdbc_error)?));
        }
        JdbcColDecoder::Json => {
            let json: serde_json::Value = serde_json::from_str(text).map_err(jdbc_error)?;
            chunk.push_owned_cell(col_idx, Value::from(json));
        }
        JdbcColDecoder::U64 => match text.parse::<u64>() {
            Ok(v) => chunk.push_cell(col_idx, ValueRef::U64(v)),
            Err(_) => chunk.push_cell(col_idx, ValueRef::Str(text)),
        },
        JdbcColDecoder::Decimal => match rust_decimal::Decimal::from_str_exact(text)
            .or_else(|_| rust_decimal::Decimal::from_scientific(text))
        {
            Ok(decimal) => chunk.push_cell(col_idx, ValueRef::Decimal(decimal)),
            Err(_) => chunk.push_cell(col_idx, ValueRef::Str(text)),
        },
        JdbcColDecoder::Date => chunk.push_cell(col_idx, ValueRef::Date(text.parse()?)),
        JdbcColDecoder::Time => chunk.push_cell(col_idx, ValueRef::Time(text.parse()?)),
        JdbcColDecoder::DateTime => chunk.push_cell(col_idx, ValueRef::DateTime(text.parse()?)),
        _ => chunk.push_cell(col_idx, ValueRef::Str(text)),
    }
    Ok(())
}

struct FetchOutcome {
    chunk: ColumnChunk,
    eof: bool,
}

async fn fetch_next_chunk(
    mut cursor: Box<ResultSetCursor>,
) -> (Box<ResultSetCursor>, Result<FetchOutcome>) {
    let result = read_chunk(&mut cursor).await;
    if result.is_err() {
        drop(cursor.close().await);
    }
    (cursor, result)
}

async fn read_chunk(cursor: &mut ResultSetCursor) -> Result<FetchOutcome> {
    let capacity = if cursor.chunks_fetched == 0 {
        INITIAL_CHUNK_CAPACITY
    } else {
        CHUNK_SIZE
    };
    let mut chunk = ColumnChunk::with_capacity(Arc::clone(&cursor.schema), capacity);
    let mut eof = false;
    let col_count = cursor.columns.len();

    for _ in 0..CHUNK_SIZE {
        let has_next = invoke_resolved0(
            &cursor.vm,
            &cursor.next_class,
            "next()Z",
            &cursor.result_set,
        )
        .await?
        .as_bool()
        .map_err(jdbc_error)?;
        if !has_next {
            eof = true;
            cursor.close().await?;
            break;
        }
        for col_idx in 0..col_count {
            cursor.read_cell_into(col_idx, &mut chunk).await?;
        }
        chunk.finish_row();
    }

    cursor.chunks_fetched += 1;
    Ok(FetchOutcome { chunk, eof })
}

type FetchFuture = BoxFuture<'static, (Box<ResultSetCursor>, Result<FetchOutcome>)>;

enum FetchState {
    Idle(Box<ResultSetCursor>),
    Fetching(FetchFuture),
    Exhausted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CursorState {
    Unstarted,
    Row,
    Batch,
}

/// Streaming JDBC [`QueryResult`] that lazily fetches bounded [`ColumnChunk`]s from a
/// `java.sql.ResultSet` and closes its underlying JDBC statement/result set on exhaustion or drop.
pub struct JdbcQueryResult<'c> {
    schema: Arc<ResultSchema>,
    active: Option<ChunkCursor>,
    cursor_state: CursorState,
    state: FetchState,
    close_target: Option<JavaValue>,
    pending_close: Option<Arc<Mutex<Vec<JavaValue>>>>,
    _connection: PhantomData<&'c mut Connection>,
}

impl fmt::Debug for JdbcQueryResult<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state_label = match &self.state {
            FetchState::Idle(_) => "Idle",
            FetchState::Fetching(_) => "Fetching",
            FetchState::Exhausted => "Exhausted",
        };
        f.debug_struct("JdbcQueryResult")
            .field("schema", &self.schema)
            .field("active", &self.active)
            .field("cursor_state", &self.cursor_state)
            .field("state", &state_label)
            .finish_non_exhaustive()
    }
}

impl Drop for JdbcQueryResult<'_> {
    fn drop(&mut self) {
        // Release any active future/cursor state before queuing deferred cleanup.
        self.state = FetchState::Exhausted;
        if let (Some(target), Some(pending)) =
            (self.close_target.take(), self.pending_close.as_ref())
        {
            pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(target);
        }
    }
}

impl JdbcQueryResult<'_> {
    /// Inspects `ResultSetMetaData`, pre-resolves all JDBC getter methods once, and returns a
    /// lazy streaming [`JdbcQueryResult`].
    pub(crate) async fn open(
        vm: Arc<VM>,
        method_cache: MethodCache,
        result_set: JavaValue,
        close_target: JavaValue,
        pending_close: Option<Arc<Mutex<Vec<JavaValue>>>>,
        is_sqlite: bool,
    ) -> Result<Self> {
        let result = Self::open_cursor(
            Arc::clone(&vm),
            method_cache.clone(),
            result_set,
            close_target.clone(),
            pending_close,
            is_sqlite,
        )
        .await;
        if result.is_err() {
            drop(invoke_cached(&vm, &method_cache, &close_target, "close()V", &[]).await);
        }
        result
    }

    async fn open_cursor(
        vm: Arc<VM>,
        method_cache: MethodCache,
        result_set: JavaValue,
        close_target: JavaValue,
        pending_close: Option<Arc<Mutex<Vec<JavaValue>>>>,
        is_sqlite: bool,
    ) -> Result<Self> {
        let metadata = invoke_cached(
            &vm,
            &method_cache,
            &result_set,
            "getMetaData()Ljava/sql/ResultSetMetaData;",
            &[],
        )
        .await?;
        let count = invoke_cached(&vm, &method_cache, &metadata, "getColumnCount()I", &[])
            .await?
            .as_i32()
            .map_err(jdbc_error)?;
        let (column_infos, columns) =
            build_column_plans(&vm, &method_cache, &result_set, &metadata, count, is_sqlite)
                .await?;

        let next_class = method_cache.resolve(&result_set, "next()Z")?;
        let was_null_class = method_cache.resolve(&result_set, "wasNull()Z")?;
        let close_class = method_cache.resolve(&close_target, "close()V")?;
        let schema = ResultSchema::new(column_infos);

        let cursor = ResultSetCursor {
            vm,
            method_cache,
            pending_close: pending_close.as_ref().map(Arc::clone),
            result_set,
            close_target: close_target.clone(),
            schema: Arc::clone(&schema),
            columns,
            next_class,
            was_null_class,
            close_class,
            chunks_fetched: 0,
            closed: false,
        };

        Ok(Self {
            schema,
            active: None,
            cursor_state: CursorState::Unstarted,
            state: FetchState::Idle(Box::new(cursor)),
            close_target: Some(close_target),
            pending_close,
            _connection: PhantomData,
        })
    }

    fn poll_next_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<ColumnChunk>>> {
        loop {
            match std::mem::replace(&mut self.state, FetchState::Exhausted) {
                FetchState::Exhausted => return Poll::Ready(Ok(None)),
                FetchState::Idle(cursor) => {
                    let fut: FetchFuture = Box::pin(local_future(fetch_next_chunk(cursor)));
                    self.state = FetchState::Fetching(fut);
                }
                FetchState::Fetching(mut fut) => match fut.as_mut().poll(cx) {
                    Poll::Pending => {
                        self.state = FetchState::Fetching(fut);
                        return Poll::Pending;
                    }
                    Poll::Ready((cursor, result)) => match result {
                        Ok(outcome) => {
                            if outcome.eof {
                                self.state = FetchState::Exhausted;
                                self.close_target = None;
                            } else {
                                self.state = FetchState::Idle(cursor);
                            }
                            return Poll::Ready(Ok(
                                (outcome.chunk.row_count() > 0).then_some(outcome.chunk)
                            ));
                        }
                        Err(error) => {
                            self.state = FetchState::Exhausted;
                            self.close_target = None;
                            return Poll::Ready(Err(error));
                        }
                    },
                },
            }
        }
    }
}

impl QueryResult for JdbcQueryResult<'_> {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(cursor) = &mut this.active {
            match this.cursor_state {
                CursorState::Row => {
                    let next = cursor.row_index() + 1;
                    if next < cursor.chunk().row_count() {
                        cursor.set_row(next);
                        return Poll::Ready(Ok(true));
                    }
                }
                CursorState::Unstarted if cursor.chunk().row_count() > 0 => {
                    cursor.set_row(0);
                    this.cursor_state = CursorState::Row;
                    return Poll::Ready(Ok(true));
                }
                CursorState::Unstarted | CursorState::Batch => {}
            }
            this.active = None;
            this.cursor_state = CursorState::Unstarted;
        }

        let Some(chunk) = std::task::ready!(this.poll_next_chunk(cx))? else {
            return Poll::Ready(Ok(false));
        };
        this.active = Some(ChunkCursor::new(chunk));
        this.cursor_state = CursorState::Row;
        Poll::Ready(Ok(true))
    }

    fn current_row(&self) -> Option<&dyn Row> {
        if self.cursor_state != CursorState::Row {
            return None;
        }
        self.active.as_ref().map(|cursor| cursor as &dyn Row)
    }

    fn poll_advance_batch(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(cursor) = &this.active {
            match this.cursor_state {
                CursorState::Unstarted if cursor.chunk().row_count() > 0 => {
                    this.cursor_state = CursorState::Batch;
                    return Poll::Ready(Ok(true));
                }
                CursorState::Row if cursor.row_index() + 1 < cursor.chunk().row_count() => {
                    return Poll::Ready(Err(Error::decode(
                        "cannot switch from row iteration to batch iteration mid-batch",
                    )));
                }
                CursorState::Unstarted | CursorState::Row | CursorState::Batch => {}
            }
        }
        this.active = None;
        this.cursor_state = CursorState::Unstarted;

        let Some(chunk) = std::task::ready!(this.poll_next_chunk(cx))? else {
            return Poll::Ready(Ok(false));
        };
        this.active = Some(ChunkCursor::new(chunk));
        this.cursor_state = CursorState::Batch;
        Poll::Ready(Ok(true))
    }

    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        if self.cursor_state != CursorState::Batch {
            return None;
        }
        self.active
            .as_ref()
            .map(|cursor| cursor.chunk() as &dyn ColumnBatch)
    }
}

impl TypedQueryResult for JdbcQueryResult<'_> {
    type Row<'r>
        = ChunkCursor
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&ChunkCursor> {
        if self.cursor_state != CursorState::Row {
            return None;
        }
        self.active.as_ref()
    }
}

fn resolve_column_decoder(
    jdbc_type: JdbcType,
    type_name: &str,
    is_sqlite: bool,
    is_signed: bool,
) -> JdbcColDecoder {
    let mut decoder = if is_sqlite && jdbc_type == JdbcType::Integer {
        // SQLite INTEGER columns can store signed 64-bit values even though sqlite-jdbc
        // reports Types.INTEGER; read via getLong and emit I32 when the value fits in
        // i32 (preserving JDBC INTEGER semantics) or I64 otherwise without truncation.
        JdbcColDecoder::SqliteInteger
    } else {
        JdbcColDecoder::from_jdbc(jdbc_type, type_name)
    };
    if !is_signed {
        decoder = match decoder {
            JdbcColDecoder::I8 => JdbcColDecoder::I16,
            JdbcColDecoder::I16 => JdbcColDecoder::I32,
            JdbcColDecoder::I32 => JdbcColDecoder::I64,
            // PostgreSQL `oid` reports Types.BIGINT with `isSigned == false` in pgjdbc
            // but is conventionally returned as signed I64; widen other unsigned BIGINTs
            // (e.g. MySQL/MariaDB BIGINT UNSIGNED) to U64.
            JdbcColDecoder::I64 if !type_name.eq_ignore_ascii_case("oid") => JdbcColDecoder::U64,
            other => other,
        };
    }
    decoder
}

async fn build_column_plans(
    vm: &Arc<VM>,
    method_cache: &MethodCache,
    result_set: &JavaValue,
    metadata: &JavaValue,
    count: i32,
    is_sqlite: bool,
) -> Result<(Vec<ColumnInfo>, Vec<ColumnPlan>)> {
    let col_count = usize::try_from(count)?;
    let mut column_infos = Vec::with_capacity(col_count);
    let mut columns = Vec::with_capacity(col_count);

    if count > 0 {
        let label_class = method_cache.resolve(metadata, "getColumnLabel(I)Ljava/lang/String;")?;
        let type_class = method_cache.resolve(metadata, "getColumnType(I)I")?;
        let type_name_class =
            method_cache.resolve(metadata, "getColumnTypeName(I)Ljava/lang/String;")?;
        let signed_class = method_cache.resolve(metadata, "isSigned(I)Z").ok();

        for index in 1..=count {
            let label = invoke_resolved1(
                vm,
                &label_class,
                "getColumnLabel(I)Ljava/lang/String;",
                metadata,
                JavaValue::Int(index),
            )
            .await?
            .as_string()
            .map_err(jdbc_error)?;
            let jdbc_type_code = invoke_resolved1(
                vm,
                &type_class,
                "getColumnType(I)I",
                metadata,
                JavaValue::Int(index),
            )
            .await?
            .as_i32()
            .map_err(jdbc_error)?;
            let jdbc_type = JdbcType::try_from(jdbc_type_code).unwrap_or(JdbcType::Other);
            let type_name = invoke_resolved1(
                vm,
                &type_name_class,
                "getColumnTypeName(I)Ljava/lang/String;",
                metadata,
                JavaValue::Int(index),
            )
            .await?
            .as_string()
            .map_err(jdbc_error)?;
            let is_signed = if let Some(sc) = &signed_class {
                invoke_resolved1(vm, sc, "isSigned(I)Z", metadata, JavaValue::Int(index))
                    .await
                    .ok()
                    .and_then(|v| v.as_bool().ok())
                    .unwrap_or(true)
            } else {
                true
            };

            let decoder = resolve_column_decoder(jdbc_type, &type_name, is_sqlite, is_signed);
            let getter_sig = decoder.getter_signature();
            let getter_class = method_cache.resolve(result_set, getter_sig)?;
            column_infos.push(ColumnInfo::with_type(
                label,
                decoder.data_type(),
                type_name,
                None,
            ));
            columns.push(ColumnPlan {
                index,
                decoder,
                getter_class,
                getter_sig,
            });
        }
    }

    Ok((column_infos, columns))
}

fn array_element(row: &dyn Row) -> Result<Value> {
    if row.len() < 2 {
        return Err(jdbc_error("JDBC array element is missing"));
    }
    Ok(row.get_ref(1)?.into_owned())
}

async fn read_array(
    vm: &Arc<VM>,
    method_cache: &MethodCache,
    pending_close: Option<Arc<Mutex<Vec<JavaValue>>>>,
    array: &JavaValue,
) -> Result<Vec<Value>> {
    let values: Result<Vec<Value>> = async {
        let result_set = invoke_cached(
            vm,
            method_cache,
            array,
            "getResultSet()Ljava/sql/ResultSet;",
            &[],
        )
        .await?;
        let mut result = JdbcQueryResult::open(
            Arc::clone(vm),
            method_cache.clone(),
            result_set.clone(),
            result_set,
            pending_close,
            false,
        )
        .await?;
        let mut elements = Vec::new();
        while let Some(row) = result.next().await? {
            elements.push(array_element(row)?);
        }
        Ok(elements)
    }
    .await;
    let free = invoke_cached(vm, method_cache, array, "free()V", &[]).await;
    let values = values?;
    free?;
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_pre_parses_types_and_special_names_case_insensitively() {
        assert!(JdbcColDecoder::from_code(i32::MAX, "unknown").is_err());
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Array, "_int4"),
            JdbcColDecoder::Array
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Other, "UUID"),
            JdbcColDecoder::Uuid
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Other, "JsonB"),
            JdbcColDecoder::Json
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Varchar, "JSON"),
            JdbcColDecoder::Json
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Bit, "bit"),
            JdbcColDecoder::Str
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Bit, "bool"),
            JdbcColDecoder::Bool
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Time, "TIMETZ"),
            JdbcColDecoder::Str
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Timestamp, "timestamptz"),
            JdbcColDecoder::Str
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::TinyInt, "TINYINT"),
            JdbcColDecoder::I8
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::SmallInt, "INT2"),
            JdbcColDecoder::I16
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Integer, "INT4"),
            JdbcColDecoder::I32
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::BigInt, "INT8"),
            JdbcColDecoder::I64
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Real, "FLOAT4"),
            JdbcColDecoder::F32
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Double, "FLOAT8"),
            JdbcColDecoder::F64
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::VarBinary, "BYTEA"),
            JdbcColDecoder::Bytes
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Numeric, "NUMERIC"),
            JdbcColDecoder::Decimal
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Date, "DATE"),
            JdbcColDecoder::Date
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Time, "TIME"),
            JdbcColDecoder::Time
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Timestamp, "TIMESTAMP"),
            JdbcColDecoder::DateTime
        );
        assert_eq!(
            JdbcColDecoder::from_jdbc(JdbcType::Varchar, "TEXT"),
            JdbcColDecoder::Str
        );

        assert_eq!(JdbcColDecoder::I32.getter_signature(), "getInt(I)I");
        assert_eq!(JdbcColDecoder::Bytes.getter_signature(), "getBytes(I)[B");
        assert_eq!(JdbcColDecoder::Uuid.data_type(), DataType::Uuid);
        assert_eq!(JdbcColDecoder::Json.data_type(), DataType::Unknown);
    }

    fn make_seeded_result(values: &[i64]) -> JdbcQueryResult<'static> {
        let schema = ResultSchema::new(vec![ColumnInfo::with_type(
            "id",
            DataType::I64,
            "BIGINT",
            Some(false),
        )]);
        let mut chunk = ColumnChunk::with_capacity(Arc::clone(&schema), values.len());
        for &v in values {
            chunk.push_cell(0, ValueRef::I64(v));
            chunk.finish_row();
        }
        JdbcQueryResult {
            schema,
            active: Some(ChunkCursor::new(chunk)),
            cursor_state: CursorState::Unstarted,
            state: FetchState::Exhausted,
            close_target: None,
            pending_close: None,
            _connection: PhantomData,
        }
    }

    #[tokio::test]
    async fn test_jdbc_cursor_state_transitions() -> Result<()> {
        use rsql_driver::RowExt;

        // 1. Batch -> Row transition must not duplicate rows 1..N from the yielded chunk
        let mut res = make_seeded_result(&[10, 20, 30]);
        assert!(format!("{res:?}").contains("Unstarted"));
        assert!(res.current_row().is_none());
        assert!(res.current_typed_row().is_none());
        assert!(res.current_batch().is_none());

        let batch = res.next_batch().await?.expect("batch");
        assert_eq!(batch.num_rows(), 3);
        assert!(res.current_batch().is_some());
        assert!(res.current_row().is_none());
        assert!(res.current_typed_row().is_none());

        // Calling next() after next_batch() advances past the yielded chunk (exhausted -> None)
        assert!(res.next().await?.is_none());
        assert!(res.current_row().is_none());
        assert!(res.current_typed_row().is_none());
        assert!(res.current_batch().is_none());

        // 2. Row -> mid-batch next_batch must return Decode error without dropping unread rows
        let mut res2 = make_seeded_result(&[10, 20, 30]);
        let r0 = res2.next().await?.expect("row 0");
        assert_eq!(r0.get::<i64>(0)?, 10);
        assert!(res2.current_row().is_some());
        assert!(res2.current_typed_row().is_some());
        assert!(res2.current_batch().is_none());

        let err = res2
            .next_batch()
            .await
            .expect_err("mid-batch switch must fail");
        assert!(matches!(err.kind(), rsql_driver::ErrorKind::Decode(_)));

        // Unread rows 1 and 2 remain readable
        assert_eq!(res2.next().await?.expect("row 1").get::<i64>(0)?, 20);
        assert_eq!(res2.next().await?.expect("row 2").get::<i64>(0)?, 30);

        // At last row of chunk (0 unread rows), next_batch succeeds and reports exhaustion
        assert!(res2.next_batch().await?.is_none());
        assert!(res2.current_row().is_none());
        assert!(res2.current_typed_row().is_none());
        assert!(res2.current_batch().is_none());
        Ok(())
    }

    #[test]
    fn test_pending_fetch_preserves_state() {
        use std::task::Waker;
        let mut result = make_seeded_result(&[]);
        result.state = FetchState::Fetching(Box::pin(std::future::pending()));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut result).poll_advance(&mut cx).is_pending());
        assert!(format!("{result:?}").contains("Fetching"));
        assert!(
            Pin::new(&mut result)
                .poll_advance_batch(&mut cx)
                .is_pending()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_invalid_jdbc_cursor_and_binary_storage() -> Result<()> {
        use ristretto_vm::{ConfigurationBuilder, Reference};
        let vm = VM::new(ConfigurationBuilder::new().build().map_err(jdbc_error)?)
            .await
            .map_err(jdbc_error)?;
        let null = JavaValue::Object(None);
        assert!(
            JdbcQueryResult::open(
                Arc::clone(&vm),
                MethodCache::default(),
                null.clone(),
                null.clone(),
                None,
                false,
            )
            .await
            .is_err()
        );

        let schema = ResultSchema::from_names(["value"]);
        let binary = JavaValue::new_object(vm.garbage_collector(), Reference::from(vec![0u8, 255]));
        let mut chunk = ColumnChunk::with_capacity(Arc::clone(&schema), 2);
        push_primitive_cell(JdbcColDecoder::Str, 0, &null, &mut chunk)?;
        chunk.finish_row();
        push_bytes_cell(0, &binary, &mut chunk)?;
        chunk.finish_row();
        let mut cursor = ChunkCursor::new(chunk);
        assert!(array_element(&cursor).is_err());
        cursor.set_row(1);
        assert_eq!(cursor.get_ref(0)?, ValueRef::Bytes(&[0, 255]));

        let bytes = ResultSchema::new(vec![ColumnInfo::with_type(
            "bin",
            DataType::Bytes,
            "BINARY",
            Some(true),
        )]);
        let mut chunk = ColumnChunk::with_capacity(bytes, 2);
        chunk.push_cell(0, ValueRef::Null);
        chunk.finish_row();
        push_bytes_cell(0, &binary, &mut chunk)?;
        chunk.finish_row();
        let mut cursor = ChunkCursor::new(chunk);
        assert_eq!(cursor.get_ref(0)?, ValueRef::Null);
        cursor.set_row(1);
        assert_eq!(cursor.get_ref(0)?, ValueRef::Bytes(&[0, 255]));

        for batch in [false, true] {
            let mut result = make_seeded_result(&[]);
            let mut invalid = Box::new(ResultSetCursor {
                vm: Arc::clone(&vm),
                method_cache: MethodCache::default(),
                pending_close: None,
                result_set: null.clone(),
                close_target: null.clone(),
                schema: Arc::clone(&schema),
                columns: vec![],
                next_class: "java/lang/Object".into(),
                was_null_class: "java/lang/Object".into(),
                close_class: "java/lang/Object".into(),
                chunks_fetched: 0,
                closed: true,
            });
            invalid.close().await?;
            assert!(
                invalid
                    .read_cell_into(0, &mut ColumnChunk::with_capacity(Arc::clone(&schema), 1))
                    .await
                    .is_err()
            );
            result.state = FetchState::Idle(invalid);
            if batch {
                assert!(result.next_batch().await.is_err());
            } else {
                assert!(result.next().await.is_err());
            }
            assert!(result.next().await?.is_none());
        }
        Ok(())
    }
}
