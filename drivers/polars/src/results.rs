use crate::value::{
    ToValue, polars_date_to_jiff, polars_datetime_to_jiff, polars_dtype_to_rsql,
    polars_time_to_jiff, polars_timestamp_to_jiff,
};
use polars::datatypes::{
    BinaryChunked, BooleanChunked, DataType, Float32Chunked, Float64Chunked, Int8Chunked,
    Int16Chunked, Int32Chunked, Int64Chunked, PolarsNumericType, StringChunked, TimeUnit,
    UInt8Chunked, UInt16Chunked, UInt32Chunked, UInt64Chunked,
};
use polars::frame::DataFrame;
use polars::prelude::{ChunkedArray, SchemaExt, StringChunkedBuilder};
use polars::series::Series;
use rsql_driver::{
    BoolColumn, BytesColumn, ColumnBatch, ColumnData, ColumnInfo, DynamicBytesColumn,
    DynamicColumn, DynamicStrColumn, Error, FromSql, NullBuffer, QueryResult, Result, ResultSchema,
    Row, StrColumn, TypedQueryResult, Value, ValueRef,
};
use std::collections::VecDeque;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

#[derive(Debug)]
struct PolarsStrColumn(StringChunked);

impl DynamicStrColumn for PolarsStrColumn {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn get(&self, index: usize) -> Option<&str> {
        if self.0.chunks().len() == 1
            && let Some(arr) = self.0.downcast_get(0)
        {
            return if index < arr.len() {
                arr.get(index)
            } else {
                None
            };
        }
        self.0.get(index)
    }
}

#[derive(Debug)]
struct PolarsBytesColumn(BinaryChunked);

impl DynamicBytesColumn for PolarsBytesColumn {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn get(&self, index: usize) -> Option<&[u8]> {
        if self.0.chunks().len() == 1
            && let Some(arr) = self.0.downcast_get(0)
        {
            return if index < arr.len() {
                arr.get(index)
            } else {
                None
            };
        }
        self.0.get(index)
    }
}

#[derive(Debug)]
struct PolarsDateColumn(Int32Chunked);

impl DynamicColumn for PolarsDateColumn {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        if index >= self.0.len() {
            return Err(Error::decode(format!("row index {index} out of bounds")));
        }
        Ok(get_primitive(&self.0, index)
            .and_then(polars_date_to_jiff)
            .map_or(ValueRef::Null, ValueRef::Date))
    }
}

#[derive(Debug)]
struct PolarsTimeColumn(Int64Chunked);

impl DynamicColumn for PolarsTimeColumn {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        if index >= self.0.len() {
            return Err(Error::decode(format!("row index {index} out of bounds")));
        }
        Ok(get_primitive(&self.0, index)
            .and_then(polars_time_to_jiff)
            .map_or(ValueRef::Null, ValueRef::Time))
    }
}

#[derive(Debug)]
struct PolarsDatetimeColumn {
    values: Int64Chunked,
    unit: TimeUnit,
}

impl DynamicColumn for PolarsDatetimeColumn {
    fn len(&self) -> usize {
        self.values.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        if index >= self.values.len() {
            return Err(Error::decode(format!("row index {index} out of bounds")));
        }
        Ok(get_primitive(&self.values, index)
            .and_then(|ts| polars_datetime_to_jiff(ts, self.unit))
            .map_or(ValueRef::Null, ValueRef::DateTime))
    }
}

#[derive(Debug)]
struct PolarsTimestampColumn {
    values: Int64Chunked,
    unit: TimeUnit,
}

impl DynamicColumn for PolarsTimestampColumn {
    fn len(&self) -> usize {
        self.values.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        if index >= self.values.len() {
            return Err(Error::decode(format!("row index {index} out of bounds")));
        }
        Ok(get_primitive(&self.values, index)
            .and_then(|ts| polars_timestamp_to_jiff(ts, self.unit))
            .map_or(ValueRef::Null, ValueRef::Timestamp))
    }
}

#[derive(Debug)]
struct PolarsDynamicColumn(Vec<Value>);

impl PolarsDynamicColumn {
    fn from_series(series: &Series) -> Self {
        let mut values = Vec::with_capacity(series.len());
        for value in series.iter() {
            values.push(value.to_value());
        }
        Self(values)
    }
}

impl DynamicColumn for PolarsDynamicColumn {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.0
            .get(index)
            .map(Value::as_ref)
            .ok_or_else(|| Error::decode(format!("row index {index} out of bounds")))
    }
}

fn get_primitive<T: PolarsNumericType>(ca: &ChunkedArray<T>, index: usize) -> Option<T::Native> {
    if ca.chunks().len() == 1
        && let Some(arr) = ca.downcast_get(0)
    {
        if index >= arr.len() {
            return None;
        }
        if let Some(validity) = arr.validity()
            && !validity.get_bit(index)
        {
            return None;
        }
        return arr.values().get(index).copied();
    }
    ca.get(index)
}

fn get_bool(ca: &BooleanChunked, index: usize) -> Option<bool> {
    if ca.chunks().len() == 1
        && let Some(arr) = ca.downcast_get(0)
    {
        return if index < arr.len() {
            arr.get(index)
        } else {
            None
        };
    }
    ca.get(index)
}

fn primitive_slice_and_nulls<T: PolarsNumericType>(
    ca: &ChunkedArray<T>,
) -> Option<(&[T::Native], Option<NullBuffer<'_>>)> {
    if ca.chunks().len() != 1 {
        return None;
    }
    let arr = ca.downcast_get(0)?;
    let values = arr.values().as_slice();
    let nulls = arr.validity().map(|bitmap| {
        let (bytes, offset, len) = bitmap.as_slice();
        NullBuffer::Bitmap { bytes, offset, len }
    });
    Some((values, nulls))
}

#[derive(Debug)]
enum PolarsColumnAccessor {
    Null { len: usize },
    Bool(BooleanChunked),
    I8(Int8Chunked),
    I16(Int16Chunked),
    I32(Int32Chunked),
    I64(Int64Chunked),
    U8(UInt8Chunked),
    U16(UInt16Chunked),
    U32(UInt32Chunked),
    U64(UInt64Chunked),
    F32(Float32Chunked),
    F64(Float64Chunked),
    Str(PolarsStrColumn),
    Bytes(PolarsBytesColumn),
    Date(PolarsDateColumn),
    Time(PolarsTimeColumn),
    Datetime(PolarsDatetimeColumn),
    Timestamp(PolarsTimestampColumn),
    Dynamic(PolarsDynamicColumn),
}

impl PolarsColumnAccessor {
    fn from_series(series: Series) -> Self {
        let series = if series.n_chunks() > 1 {
            series.rechunk()
        } else {
            series
        };

        Self::typed(&series).unwrap_or_else(|| Self::fallback_to_string(&series))
    }

    fn typed(series: &Series) -> Option<Self> {
        Some(match series.dtype() {
            DataType::Null => Self::Null { len: series.len() },
            DataType::Boolean => Self::Bool(series.bool().ok()?.clone()),
            DataType::Int8 => Self::I8(series.i8().ok()?.clone()),
            DataType::Int16 => Self::I16(series.i16().ok()?.clone()),
            DataType::Int32 => Self::I32(series.i32().ok()?.clone()),
            DataType::Int64 => Self::I64(series.i64().ok()?.clone()),
            DataType::UInt8 => Self::U8(series.u8().ok()?.clone()),
            DataType::UInt16 => Self::U16(series.u16().ok()?.clone()),
            DataType::UInt32 => Self::U32(series.u32().ok()?.clone()),
            DataType::UInt64 => Self::U64(series.u64().ok()?.clone()),
            DataType::Float32 => Self::F32(series.f32().ok()?.clone()),
            DataType::Float64 => Self::F64(series.f64().ok()?.clone()),
            DataType::String => Self::Str(PolarsStrColumn(series.str().ok()?.clone())),
            DataType::Binary => Self::Bytes(PolarsBytesColumn(series.binary().ok()?.clone())),
            DataType::BinaryOffset => {
                let casted = series.cast(&DataType::Binary).ok()?;
                Self::Bytes(PolarsBytesColumn(casted.binary().ok()?.clone()))
            }
            DataType::Date => Self::Date(PolarsDateColumn(
                series.to_physical_repr().i32().ok()?.clone(),
            )),
            DataType::Time => Self::Time(PolarsTimeColumn(
                series.to_physical_repr().i64().ok()?.clone(),
            )),
            DataType::Datetime(unit, tz) => {
                let values = series.to_physical_repr().i64().ok()?.clone();
                let unit = *unit;
                if tz.is_some() {
                    Self::Timestamp(PolarsTimestampColumn { values, unit })
                } else {
                    Self::Datetime(PolarsDatetimeColumn { values, unit })
                }
            }
            DataType::List(_) | DataType::Array(_, _) | DataType::Struct(_) => {
                Self::Dynamic(PolarsDynamicColumn::from_series(series))
            }
            _ => return None,
        })
    }

    fn fallback_to_string(series: &Series) -> Self {
        let safe_to_cast = !matches!(
            series.dtype(),
            DataType::Date
                | DataType::Time
                | DataType::Datetime(_, _)
                | DataType::List(_)
                | DataType::Array(_, _)
                | DataType::Struct(_)
        );
        if safe_to_cast
            && let Ok(casted) = series.cast(&DataType::String)
            && let Ok(ca) = casted.str()
        {
            return Self::Str(PolarsStrColumn(ca.clone()));
        }
        let mut builder = StringChunkedBuilder::new(series.name().clone(), series.len());
        for value in series.iter() {
            match value.to_value() {
                Value::Null => builder.append_null(),
                Value::String(s) => builder.append_value(s),
                other => builder.append_value(other.to_string()),
            }
        }
        Self::Str(PolarsStrColumn(builder.finish()))
    }

    fn as_column_data(&self) -> Result<ColumnData<'_>> {
        macro_rules! prim_col {
            ($ca:expr, $variant:ident) => {{
                let (values, nulls) = primitive_slice_and_nulls($ca)
                    .ok_or_else(|| Error::decode("expected single-chunk primitive column"))?;
                Ok(ColumnData::$variant { values, nulls })
            }};
        }

        match self {
            Self::Null { len } => Ok(ColumnData::Null { len: *len }),
            Self::Bool(ca) => {
                let arr = ca
                    .downcast_get(0)
                    .filter(|_| ca.chunks().len() == 1)
                    .ok_or_else(|| Error::decode("expected single-chunk boolean column"))?;
                let (bytes, offset, len) = arr.values().as_slice();
                let nulls = arr.validity().map(|bitmap| {
                    let (n_bytes, n_offset, n_len) = bitmap.as_slice();
                    NullBuffer::Bitmap {
                        bytes: n_bytes,
                        offset: n_offset,
                        len: n_len,
                    }
                });
                Ok(ColumnData::Bool(BoolColumn::Bitmap {
                    bytes,
                    offset,
                    len,
                    nulls,
                }))
            }
            Self::I8(ca) => prim_col!(ca, I8),
            Self::I16(ca) => prim_col!(ca, I16),
            Self::I32(ca) => prim_col!(ca, I32),
            Self::I64(ca) => prim_col!(ca, I64),
            Self::U8(ca) => prim_col!(ca, U8),
            Self::U16(ca) => prim_col!(ca, U16),
            Self::U32(ca) => prim_col!(ca, U32),
            Self::U64(ca) => prim_col!(ca, U64),
            Self::F32(ca) => prim_col!(ca, F32),
            Self::F64(ca) => prim_col!(ca, F64),
            Self::Str(col) => Ok(ColumnData::Str(StrColumn::Dynamic(col))),
            Self::Bytes(col) => Ok(ColumnData::Bytes(BytesColumn::Dynamic(col))),
            Self::Date(col) => Ok(ColumnData::Dynamic(col)),
            Self::Time(col) => Ok(ColumnData::Dynamic(col)),
            Self::Datetime(col) => Ok(ColumnData::Dynamic(col)),
            Self::Timestamp(col) => Ok(ColumnData::Dynamic(col)),
            Self::Dynamic(col) => Ok(ColumnData::Dynamic(col)),
        }
    }

    fn get_ref(&self, row: usize) -> Result<ValueRef<'_>> {
        macro_rules! prim_ref {
            ($ca:expr, $variant:ident) => {{
                if row >= $ca.len() {
                    return Err(Error::decode(format!("row index {row} out of bounds")));
                }
                Ok(get_primitive($ca, row).map_or(ValueRef::Null, ValueRef::$variant))
            }};
        }

        match self {
            Self::Null { len } => {
                if row >= *len {
                    Err(Error::decode(format!("row index {row} out of bounds")))
                } else {
                    Ok(ValueRef::Null)
                }
            }
            Self::Bool(ca) => {
                if row >= ca.len() {
                    return Err(Error::decode(format!("row index {row} out of bounds")));
                }
                Ok(get_bool(ca, row).map_or(ValueRef::Null, ValueRef::Bool))
            }
            Self::I8(ca) => prim_ref!(ca, I8),
            Self::I16(ca) => prim_ref!(ca, I16),
            Self::I32(ca) => prim_ref!(ca, I32),
            Self::I64(ca) => prim_ref!(ca, I64),
            Self::U8(ca) => prim_ref!(ca, U8),
            Self::U16(ca) => prim_ref!(ca, U16),
            Self::U32(ca) => prim_ref!(ca, U32),
            Self::U64(ca) => prim_ref!(ca, U64),
            Self::F32(ca) => prim_ref!(ca, F32),
            Self::F64(ca) => prim_ref!(ca, F64),
            Self::Str(col) => {
                if row >= col.len() {
                    return Err(Error::decode(format!("row index {row} out of bounds")));
                }
                Ok(col.get(row).map_or(ValueRef::Null, ValueRef::Str))
            }
            Self::Bytes(col) => {
                if row >= col.len() {
                    return Err(Error::decode(format!("row index {row} out of bounds")));
                }
                Ok(col.get(row).map_or(ValueRef::Null, ValueRef::Bytes))
            }
            Self::Date(col) => col.get_ref(row),
            Self::Time(col) => col.get_ref(row),
            Self::Datetime(col) => col.get_ref(row),
            Self::Timestamp(col) => col.get_ref(row),
            Self::Dynamic(col) => col.get_ref(row),
        }
    }

    #[inline]
    fn get_bool_at(&self, row: usize) -> Result<Option<bool>> {
        if let Self::Bool(ca) = self {
            if row >= ca.len() {
                return Err(Error::decode(format!("row index {row} out of bounds")));
            }
            return Ok(get_bool(ca, row));
        }
        match self.get_ref(row)? {
            ValueRef::Null => Ok(None),
            value => bool::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_i32_at(&self, row: usize) -> Result<Option<i32>> {
        match self {
            Self::I32(ca) if row < ca.len() => Ok(get_primitive(ca, row)),
            Self::I16(ca) if row < ca.len() => Ok(get_primitive(ca, row).map(i32::from)),
            Self::I8(ca) if row < ca.len() => Ok(get_primitive(ca, row).map(i32::from)),
            Self::U16(ca) if row < ca.len() => Ok(get_primitive(ca, row).map(i32::from)),
            Self::U8(ca) if row < ca.len() => Ok(get_primitive(ca, row).map(i32::from)),
            _ => match self.get_ref(row)? {
                ValueRef::Null => Ok(None),
                value => i32::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_i64_at(&self, row: usize) -> Result<Option<i64>> {
        match self {
            Self::I64(ca) if row < ca.len() => Ok(get_primitive(ca, row)),
            Self::I32(ca) if row < ca.len() => Ok(get_primitive(ca, row).map(i64::from)),
            Self::I16(ca) if row < ca.len() => Ok(get_primitive(ca, row).map(i64::from)),
            Self::I8(ca) if row < ca.len() => Ok(get_primitive(ca, row).map(i64::from)),
            Self::U32(ca) if row < ca.len() => Ok(get_primitive(ca, row).map(i64::from)),
            Self::U16(ca) if row < ca.len() => Ok(get_primitive(ca, row).map(i64::from)),
            Self::U8(ca) if row < ca.len() => Ok(get_primitive(ca, row).map(i64::from)),
            _ => match self.get_ref(row)? {
                ValueRef::Null => Ok(None),
                value => i64::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_f32_at(&self, row: usize) -> Result<Option<f32>> {
        if let Self::F32(ca) = self
            && row < ca.len()
        {
            return Ok(get_primitive(ca, row));
        }
        match self.get_ref(row)? {
            ValueRef::Null => Ok(None),
            value => f32::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_f64_at(&self, row: usize) -> Result<Option<f64>> {
        match self {
            Self::F64(ca) if row < ca.len() => Ok(get_primitive(ca, row)),
            Self::F32(ca) if row < ca.len() => Ok(get_primitive(ca, row).map(f64::from)),
            _ => match self.get_ref(row)? {
                ValueRef::Null => Ok(None),
                value => f64::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_str_at(&self, row: usize) -> Result<Option<&str>> {
        if let Self::Str(col) = self
            && row < col.len()
        {
            return Ok(col.get(row));
        }
        match self.get_ref(row)? {
            ValueRef::Null => Ok(None),
            value => <&str>::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_bytes_at(&self, row: usize) -> Result<Option<&[u8]>> {
        if let Self::Bytes(col) = self
            && row < col.len()
        {
            return Ok(col.get(row));
        }
        match self.get_ref(row)? {
            ValueRef::Null => Ok(None),
            value => <&[u8]>::from_value_ref(value).map(Some),
        }
    }
}

/// Zero-copy columnar batch backed by a single-chunk Polars `DataFrame`.
#[derive(Debug)]
struct PolarsDataFrameBatch {
    schema: Arc<ResultSchema>,
    num_rows: usize,
    columns: Vec<PolarsColumnAccessor>,
}

impl PolarsDataFrameBatch {
    fn from_chunk(schema: Arc<ResultSchema>, chunk: &DataFrame) -> Self {
        let num_rows = chunk.height();
        let columns = chunk
            .columns()
            .iter()
            .map(|col| PolarsColumnAccessor::from_series(col.as_materialized_series().clone()))
            .collect();
        Self {
            schema,
            num_rows,
            columns,
        }
    }
}

impl ColumnBatch for PolarsDataFrameBatch {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn num_rows(&self) -> usize {
        self.num_rows
    }

    fn column(&self, index: usize) -> Result<ColumnData<'_>> {
        let accessor = self
            .columns
            .get(index)
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))?;
        accessor.as_column_data()
    }
}

/// Concrete zero-copy row cursor over a Polars `DataFrame` chunk.
#[derive(Debug)]
pub struct PolarsBatchCursor {
    batch: PolarsDataFrameBatch,
    row_index: usize,
}

impl PolarsBatchCursor {
    const fn new(batch: PolarsDataFrameBatch) -> Self {
        Self {
            batch,
            row_index: 0,
        }
    }

    const fn batch(&self) -> &PolarsDataFrameBatch {
        &self.batch
    }

    #[inline]
    fn accessor(&self, index: usize) -> Result<&PolarsColumnAccessor> {
        self.batch
            .columns
            .get(index)
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))
    }
}

impl Row for PolarsBatchCursor {
    #[inline]
    fn schema(&self) -> &ResultSchema {
        &self.batch.schema
    }

    #[inline]
    fn len(&self) -> usize {
        self.batch.columns.len()
    }

    #[inline]
    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.accessor(index)?.get_ref(self.row_index)
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        self.accessor(index)?.get_bool_at(self.row_index)
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        self.accessor(index)?.get_i32_at(self.row_index)
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        self.accessor(index)?.get_i64_at(self.row_index)
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        self.accessor(index)?.get_f32_at(self.row_index)
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        self.accessor(index)?.get_f64_at(self.row_index)
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        self.accessor(index)?.get_str_at(self.row_index)
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        self.accessor(index)?.get_bytes_at(self.row_index)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CursorState {
    Unstarted,
    Row,
    Batch,
}

/// Zero-copy columnar and row-cursor [`QueryResult`] backed by Polars `DataFrame` chunks.
#[derive(Debug)]
pub struct PolarsQueryResult {
    schema: Arc<ResultSchema>,
    chunks: VecDeque<DataFrame>,
    active: Option<PolarsBatchCursor>,
    state: CursorState,
}

impl PolarsQueryResult {
    /// Creates a [`PolarsQueryResult`] from a materialized Polars [`DataFrame`].
    ///
    /// Takes ownership of single-chunk frames directly with zero copying, and converts
    /// multi-chunk frames lazily one chunk at a time so consumed chunks are freed immediately.
    #[must_use]
    pub fn from_data_frame(mut data_frame: DataFrame) -> Self {
        let columns: Vec<ColumnInfo> = data_frame
            .schema()
            .iter_fields()
            .map(|field| {
                let dtype = polars_dtype_to_rsql(field.dtype());
                ColumnInfo::with_type(
                    field.name().as_str(),
                    dtype,
                    field.dtype().to_string(),
                    None,
                )
            })
            .collect();
        let schema = ResultSchema::new(columns);

        let mut chunks = VecDeque::new();
        if data_frame.height() > 0 {
            if data_frame.columns().iter().all(|col| col.n_chunks() <= 1) {
                chunks.push_back(data_frame);
            } else {
                chunks.extend(data_frame.split_chunks().filter(|chunk| chunk.height() > 0));
            }
        }

        Self {
            schema,
            chunks,
            active: None,
            state: CursorState::Unstarted,
        }
    }

    // Construction filters empty frames, so every queued chunk contains a first row.
    fn advance_chunk(&mut self, state: CursorState) -> bool {
        self.active = self.chunks.pop_front().map(|chunk| {
            PolarsBatchCursor::new(PolarsDataFrameBatch::from_chunk(
                Arc::clone(&self.schema),
                &chunk,
            ))
        });
        let has_rows = self.active.is_some();
        self.state = if has_rows {
            state
        } else {
            CursorState::Unstarted
        };
        has_rows
    }
}

impl QueryResult for PolarsQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(cursor) = &mut this.active
            && this.state == CursorState::Row
            && cursor.row_index + 1 < cursor.batch.num_rows()
        {
            cursor.row_index += 1;
            return Poll::Ready(Ok(true));
        }
        Poll::Ready(Ok(this.advance_chunk(CursorState::Row)))
    }

    fn current_row(&self) -> Option<&dyn Row> {
        if self.state != CursorState::Row {
            return None;
        }
        self.active.as_ref().map(|cursor| cursor as &dyn Row)
    }

    fn poll_advance_batch(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(cursor) = &this.active
            && this.state == CursorState::Row
            && cursor.row_index + 1 < cursor.batch.num_rows()
        {
            return Poll::Ready(Err(Error::decode(
                "cannot switch from row iteration to batch iteration mid-batch",
            )));
        }
        Poll::Ready(Ok(this.advance_chunk(CursorState::Batch)))
    }

    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        if self.state != CursorState::Batch {
            return None;
        }
        self.active
            .as_ref()
            .map(|cursor| cursor.batch() as &dyn ColumnBatch)
    }
}

impl TypedQueryResult for PolarsQueryResult {
    type Row<'r>
        = PolarsBatchCursor
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&PolarsBatchCursor> {
        if self.state != CursorState::Row {
            return None;
        }
        self.active.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use polars::prelude::{Column, NamedFrom};
    use rsql_driver::{QueryResultExt, RowExt};

    #[tokio::test]
    async fn test_polars_query_result_row_and_batch_zero_copy() {
        let df1 = DataFrame::new_infer_height(vec![
            Column::from(Series::new("id".into(), &[Some(1i64), None, Some(3i64)])),
            Column::from(Series::new(
                "name".into(),
                &[Some("Alice"), Some("Bob"), None],
            )),
            Column::from(Series::new(
                "active".into(),
                &[Some(true), Some(false), None],
            )),
            Column::from(Series::new("score".into(), &[1.5f64, 2.5f64, 3.5f64])),
        ])
        .expect("df1");

        let df2 = DataFrame::new_infer_height(vec![
            Column::from(Series::new("id".into(), &[Some(4i64)])),
            Column::from(Series::new("name".into(), &[Some("Cara")])),
            Column::from(Series::new("active".into(), &[Some(true)])),
            Column::from(Series::new("score".into(), &[4.5f64])),
        ])
        .expect("df2");

        let mut combined = df1;
        combined.vstack_mut_owned(df2).expect("vstack");

        // Test row-by-row zero-copy access across multiple chunks
        let mut row_result = PolarsQueryResult::from_data_frame(combined.clone());
        let mut rows = Vec::new();
        while let Some(row) = row_result.next().await.expect("next") {
            let id: Option<i64> = row.get(0).expect("id");
            let name: Option<&str> = row.get(1).expect("name");
            let active: Option<bool> = row.get(2).expect("active");
            let score: f64 = row.get(3).expect("score");
            rows.push((id, name.map(ToString::to_string), active, score));
        }
        assert_eq!(
            rows,
            vec![
                (Some(1), Some("Alice".to_string()), Some(true), 1.5),
                (None, Some("Bob".to_string()), Some(false), 2.5),
                (Some(3), None, None, 3.5),
                (Some(4), Some("Cara".to_string()), Some(true), 4.5),
            ]
        );

        // Test columnar batch fast-path across multiple chunks
        let mut batch_result = PolarsQueryResult::from_data_frame(combined);
        let mut total_rows = 0;
        let mut batch_count = 0;
        while let Some(batch) = batch_result.next_batch().await.expect("batch") {
            batch_count += 1;
            total_rows += batch.num_rows();
            assert!(matches!(
                batch.column(0).expect("c0"),
                ColumnData::I64 { .. }
            ));
            assert!(matches!(
                batch.column(1).expect("c1"),
                ColumnData::Str(StrColumn::Dynamic(_))
            ));
            assert!(matches!(
                batch.column(2).expect("c2"),
                ColumnData::Bool(BoolColumn::Bitmap { .. })
            ));
            assert!(matches!(
                batch.column(3).expect("c3"),
                ColumnData::F64 { .. }
            ));
        }
        assert_eq!(batch_count, 2);
        assert_eq!(total_rows, 4);
    }

    fn build_all_types_df() -> DataFrame {
        use polars::datatypes::Categories;
        use polars::prelude::{IntoSeries, StructChunked};

        let null_s = Series::new_null("c_null".into(), 2);
        let bool_s = Series::new("c_bool".into(), &[Some(true), None]);
        let i8_s = Series::new("c_i8".into(), &[Some(1i8), None]);
        let i16_s = Series::new("c_i16".into(), &[Some(2i16), None]);
        let i32_s = Series::new("c_i32".into(), &[Some(3i32), None]);
        let i64_s = Series::new("c_i64".into(), &[Some(4i64), None]);
        let u32_s = Series::new("c_u32".into(), &[Some(7u32), None]);
        let u64_s = Series::new("c_u64".into(), &[Some(8u64), None]);
        let f32_s = Series::new("c_f32".into(), &[Some(1.5f32), None]);
        let f64_s = Series::new("c_f64".into(), &[Some(2.5f64), None]);
        let str_s = Series::new("c_str".into(), &[Some("hello"), None]);
        let bin_s = Series::new("c_bin".into(), &[Some(b"xyz".as_slice()), None]);
        let date_s = Series::new("c_date".into(), &[Some(18_628i32), None])
            .cast(&DataType::Date)
            .expect("date");
        let time_s = Series::new("c_time".into(), &[Some(3_600_000_000_000i64), None])
            .cast(&DataType::Time)
            .expect("time");
        let millis_dt = Series::new("c_dt_ms".into(), &[Some(1_704_067_200_000i64), None])
            .cast(&DataType::Datetime(TimeUnit::Milliseconds, None))
            .expect("dt_ms");
        let micros_dt = Series::new("c_dt_us".into(), &[Some(1_704_067_200_000_000i64), None])
            .cast(&DataType::Datetime(TimeUnit::Microseconds, None))
            .expect("dt_us");
        let nanos_dt = Series::new(
            "c_dt_ns".into(),
            &[Some(1_704_067_200_000_000_000i64), None],
        )
        .cast(&DataType::Datetime(TimeUnit::Nanoseconds, None))
        .expect("dt_ns");
        let list_s = Series::new(
            "c_list".into(),
            &[Some(Series::new("".into(), &[1i32, 2i32])), None],
        );
        let sf1 = Series::new("k".into(), &[Some(10i32), None]);
        let struct_s = StructChunked::from_series("c_struct".into(), 2, [sf1].iter())
            .expect("struct")
            .into_series();
        let cat_dtype = DataType::from_categories(Categories::global());
        let cat_s = Series::new("c_cat".into(), &[Some("cat_a"), None])
            .cast(&cat_dtype)
            .expect("cat");
        let dec_s = Series::new("c_dec".into(), &[Some(12_345i64), None])
            .cast(&DataType::Decimal(10, 2))
            .expect("dec");
        let dur_s = Series::new("c_dur".into(), &[Some(1_000i64), None])
            .cast(&DataType::Duration(TimeUnit::Milliseconds))
            .expect("dur");

        DataFrame::new_infer_height(vec![
            Column::from(null_s),
            Column::from(bool_s),
            Column::from(i8_s),
            Column::from(i16_s),
            Column::from(i32_s),
            Column::from(i64_s),
            Column::from(u32_s),
            Column::from(u64_s),
            Column::from(f32_s),
            Column::from(f64_s),
            Column::from(str_s),
            Column::from(bin_s),
            Column::from(date_s),
            Column::from(time_s),
            Column::from(millis_dt),
            Column::from(micros_dt),
            Column::from(nanos_dt),
            Column::from(list_s),
            Column::from(struct_s),
            Column::from(cat_s),
            Column::from(dec_s),
            Column::from(dur_s),
        ])
        .expect("all types df")
    }

    #[tokio::test]
    async fn test_all_polars_dtypes_row_and_batch_and_bounds() -> Result<()> {
        use polars::prelude::NewChunkedArray;
        let df = build_all_types_df();
        let col_count = df.width();

        // Row path
        let mut row_res = PolarsQueryResult::from_data_frame(df.clone());
        assert!(row_res.current_row().is_none());
        assert!(row_res.current_batch().is_none());

        let r0 = row_res.next().await?.expect("row 0");
        assert_eq!(r0.len(), col_count);
        assert_eq!(r0.schema().len(), col_count);
        assert_eq!(r0.get_ref(0)?, ValueRef::Null);
        assert_eq!(r0.get_ref(1)?, ValueRef::Bool(true));
        assert_eq!(r0.get_ref(2)?, ValueRef::I8(1));
        assert_eq!(r0.get_ref(3)?, ValueRef::I16(2));
        assert_eq!(r0.get_ref(4)?, ValueRef::I32(3));
        assert_eq!(r0.get_ref(5)?, ValueRef::I64(4));
        assert_eq!(r0.get_ref(6)?, ValueRef::U32(7));
        assert_eq!(r0.get_ref(7)?, ValueRef::U64(8));
        assert_eq!(r0.get_ref(8)?, ValueRef::F32(1.5));
        assert_eq!(r0.get_ref(9)?, ValueRef::F64(2.5));
        assert_eq!(r0.get_ref(10)?, ValueRef::Str("hello"));
        assert_eq!(r0.get_ref(11)?, ValueRef::Bytes(b"xyz"));
        assert!(matches!(r0.get_ref(12)?, ValueRef::Date(_)));
        assert!(matches!(r0.get_ref(13)?, ValueRef::Time(_)));
        assert!(matches!(r0.get_ref(14)?, ValueRef::DateTime(_)));
        assert!(matches!(r0.get_ref(15)?, ValueRef::DateTime(_)));
        assert!(matches!(r0.get_ref(16)?, ValueRef::DateTime(_)));
        assert!(matches!(r0.get_ref(17)?, ValueRef::Array(_)));
        assert!(matches!(r0.get_ref(18)?, ValueRef::Map(_)));
        assert_eq!(r0.get_ref(19)?, ValueRef::Str("cat_a"));
        assert!(matches!(r0.get_ref(20)?, ValueRef::Str(_)));
        assert!(matches!(r0.get_ref(21)?, ValueRef::Str(_)));
        assert!(r0.get_ref(999).is_err());

        // Row 1 (nulls)
        let r1 = row_res.next().await?.expect("row 1");
        for idx in 0..col_count {
            if idx == 18 {
                assert!(matches!(r1.get_ref(idx)?, ValueRef::Map(_)));
            } else {
                assert_eq!(r1.get_ref(idx)?, ValueRef::Null);
            }
        }
        assert!(row_res.next().await?.is_none());

        // Also directly exercise U8 and U16 PolarsColumnAccessor variants
        let u8_acc = PolarsColumnAccessor::U8(UInt8Chunked::from_iter_options(
            "c_u8".into(),
            [Some(5u8), None].into_iter(),
        ));
        assert_eq!(u8_acc.get_ref(0)?, ValueRef::U8(5));
        assert_eq!(u8_acc.get_ref(1)?, ValueRef::Null);
        assert!(u8_acc.get_ref(99).is_err());
        assert!(matches!(u8_acc.as_column_data()?, ColumnData::U8 { .. }));

        let u16_acc = PolarsColumnAccessor::U16(UInt16Chunked::from_iter_options(
            "c_u16".into(),
            [Some(6u16), None].into_iter(),
        ));
        assert_eq!(u16_acc.get_ref(0)?, ValueRef::U16(6));
        assert_eq!(u16_acc.get_ref(1)?, ValueRef::Null);
        assert!(u16_acc.get_ref(99).is_err());
        assert!(matches!(u16_acc.as_column_data()?, ColumnData::U16 { .. }));

        // ColumnBatch path
        let mut batch_res = PolarsQueryResult::from_data_frame(df);
        let batch = batch_res.next_batch().await?.expect("batch");
        assert_eq!(batch.schema().len(), col_count);
        assert_eq!(batch.num_rows(), 2);
        assert!(batch.column(999).is_err());

        for idx in 0..col_count {
            let col = batch.column(idx)?;
            assert_eq!(col.len(), 2);
            let _v0 = col.get_value_ref(0)?;
            let _v1 = col.get_value_ref(1)?;
            assert!(col.get_value_ref(99).is_err());
        }
        assert!(batch_res.next_batch().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_empty_df_and_multichunk_accessors() {
        let empty_df = DataFrame::new_infer_height(vec![Column::from(Series::new(
            "id".into(),
            Vec::<i64>::new(),
        ))])
        .expect("empty_df");

        let mut res = PolarsQueryResult::from_data_frame(empty_df.clone());
        assert_eq!(res.schema().len(), 1);
        assert!(res.current_row().is_none());
        assert!(res.current_batch().is_none());
        assert!(res.next().await.expect("next").is_none());

        let mut res_b = PolarsQueryResult::from_data_frame(empty_df);
        assert!(res_b.next_batch().await.expect("batch").is_none());

        // Multi-chunk helpers directly
        let mut s_str = Series::new("s".into(), &[Some("a"), None]);
        s_str
            .append(&Series::new("s".into(), &[Some("b")]))
            .expect("append str");
        assert_eq!(s_str.n_chunks(), 2);
        let str_col = PolarsStrColumn(s_str.str().expect("str").clone());
        assert_eq!(str_col.len(), 3);
        assert_eq!(str_col.get(0), Some("a"));
        assert_eq!(str_col.get(1), None);
        assert_eq!(str_col.get(2), Some("b"));

        // Single-chunk out-of-bounds for str, bytes, bool, primitive
        let single_str = PolarsStrColumn(Series::new("s".into(), &["a"]).str().expect("s").clone());
        assert_eq!(single_str.get(0), Some("a"));
        assert_eq!(single_str.get(5), None);

        let mut s_bin = Series::new("b".into(), &[Some(b"12".as_slice()), None]);
        s_bin
            .append(&Series::new("b".into(), &[Some(b"34".as_slice())]))
            .expect("append bin");
        let bin_col = PolarsBytesColumn(s_bin.binary().expect("bin").clone());
        assert_eq!(bin_col.len(), 3);
        assert_eq!(bin_col.get(0), Some(b"12".as_slice()));
        assert_eq!(bin_col.get(2), Some(b"34".as_slice()));

        let single_bin = PolarsBytesColumn(
            Series::new("b".into(), &[b"12".as_slice()])
                .binary()
                .expect("b")
                .clone(),
        );
        assert_eq!(single_bin.get(0), Some(b"12".as_slice()));
        assert_eq!(single_bin.get(5), None);

        let mut s_i32 = Series::new("i".into(), &[Some(1i32), None]);
        s_i32
            .append(&Series::new("i".into(), &[Some(2i32)]))
            .expect("append i32");
        assert_eq!(get_primitive(s_i32.i32().expect("i32"), 2), Some(2));
        let single_i32 = Series::new("i".into(), &[Some(1i32), None]);
        assert_eq!(get_primitive(single_i32.i32().expect("i32"), 5), None);

        let mut s_bool = Series::new("b".into(), &[Some(true), None]);
        s_bool
            .append(&Series::new("b".into(), &[Some(false)]))
            .expect("append bool");
        assert_eq!(get_bool(s_bool.bool().expect("bool"), 2), Some(false));
        let single_bool = Series::new("b".into(), &[Some(true), None]);
        assert_eq!(get_bool(single_bool.bool().expect("bool"), 5), None);

        // Reading just the first chunk would silently truncate the batch.
        let ints = PolarsColumnAccessor::I32(s_i32.i32().expect("i32").clone());
        let flags = PolarsColumnAccessor::Bool(s_bool.bool().expect("bool").clone());
        assert!(ints.as_column_data().is_err());
        assert!(flags.as_column_data().is_err());

        // Multi-chunk rechunk path inside PolarsColumnAccessor::from_series
        let rechunked = PolarsColumnAccessor::from_series(s_i32);
        assert_eq!(rechunked.get_ref(2).expect("ref"), ValueRef::I32(2));
        assert!(rechunked.get_ref(99).is_err());

        // Direct out-of-bounds checks on Null/Bool/Str/Bytes accessors
        let null_acc = PolarsColumnAccessor::Null { len: 1 };
        assert_eq!(null_acc.get_ref(0).expect("null"), ValueRef::Null);
        assert!(null_acc.get_ref(1).is_err());

        let bool_acc = PolarsColumnAccessor::from_series(single_bool);
        assert!(bool_acc.get_ref(99).is_err());
        let str_acc = PolarsColumnAccessor::from_series(Series::new("s".into(), &["a"]));
        assert!(str_acc.get_ref(99).is_err());
        let bytes_acc =
            PolarsColumnAccessor::from_series(Series::new("b".into(), &[b"a".as_slice()]));
        assert!(bytes_acc.get_ref(99).is_err());
    }

    #[tokio::test]
    async fn test_polars_typed_getters_and_widening() -> Result<()> {
        use polars::prelude::NewChunkedArray;
        let df = build_all_types_df();
        let mut res = PolarsQueryResult::from_data_frame(df.clone());
        assert!(res.current_typed_row().is_none());
        let r0 = res.next().await?.expect("row 0");
        assert_eq!(r0.get_i32(4)?, Some(3));
        assert_eq!(r0.get_f32(8)?.map(f32::to_bits), Some(1.5f32.to_bits()));
        assert_eq!(r0.get_bytes(11)?, Some(b"xyz".as_slice()));
        assert!(res.current_typed_row().is_some());

        // Direct accessor typed getters covering widening, fallback, NULL, and out-of-bounds
        let batch = PolarsDataFrameBatch::from_chunk(
            ResultSchema::from_names(df.get_column_names().iter().map(|s| s.as_str())),
            &df,
        );
        assert!(batch.columns[1].get_bool_at(99).is_err());
        assert_eq!(batch.columns[0].get_bool_at(0)?, None);
        assert_eq!(batch.columns[2].get_bool_at(0)?, Some(true));
        for idx in [2, 3, 4] {
            assert!(batch.columns[idx].get_i32_at(0)?.is_some());
            assert_eq!(batch.columns[idx].get_i32_at(1)?, None);
        }
        assert_eq!(batch.columns[0].get_i32_at(0)?, None);
        assert_eq!(batch.columns[5].get_i32_at(0)?, Some(4));
        for idx in [2, 3, 4, 5, 6] {
            assert!(batch.columns[idx].get_i64_at(0)?.is_some());
            assert_eq!(batch.columns[idx].get_i64_at(1)?, None);
        }
        assert_eq!(batch.columns[0].get_i64_at(0)?, None);
        assert_eq!(batch.columns[7].get_i64_at(0)?, Some(8));
        assert_eq!(
            batch.columns[8].get_f32_at(0)?.map(f32::to_bits),
            Some(1.5f32.to_bits())
        );
        assert_eq!(batch.columns[0].get_f32_at(0)?, None);
        assert_eq!(
            batch.columns[2].get_f32_at(0)?.map(f32::to_bits),
            Some(1.0f32.to_bits())
        );
        assert_eq!(
            batch.columns[8].get_f64_at(0)?.map(f64::to_bits),
            Some(1.5f64.to_bits())
        );
        assert_eq!(batch.columns[0].get_f64_at(0)?, None);
        assert_eq!(
            batch.columns[2].get_f64_at(0)?.map(f64::to_bits),
            Some(1.0f64.to_bits())
        );
        assert_eq!(batch.columns[0].get_str_at(0)?, None);
        assert!(batch.columns[1].get_str_at(0).is_err());
        assert_eq!(batch.columns[11].get_bytes_at(0)?, Some(b"xyz".as_slice()));
        assert_eq!(batch.columns[0].get_bytes_at(0)?, None);
        assert!(batch.columns[1].get_bytes_at(0).is_err());

        let u8_acc = PolarsColumnAccessor::U8(UInt8Chunked::from_iter_options(
            "u8".into(),
            [Some(5u8), None].into_iter(),
        ));
        assert_eq!(u8_acc.get_i32_at(0)?, Some(5));
        assert_eq!(u8_acc.get_i64_at(0)?, Some(5));
        let u16_acc = PolarsColumnAccessor::U16(UInt16Chunked::from_iter_options(
            "u16".into(),
            [Some(6u16), None].into_iter(),
        ));
        assert_eq!(u16_acc.get_i32_at(0)?, Some(6));
        assert_eq!(u16_acc.get_i64_at(0)?, Some(6));
        Ok(())
    }

    #[tokio::test]
    async fn test_polars_cursor_state_transitions() -> Result<()> {
        let df1 = DataFrame::new_infer_height(vec![Column::from(Series::new(
            "id".into(),
            &[10i64, 20i64],
        ))])
        .map_err(Error::io_from)?;
        let df2 = DataFrame::new_infer_height(vec![Column::from(Series::new(
            "id".into(),
            &[30i64, 40i64],
        ))])
        .map_err(Error::io_from)?;
        let mut combined = df1;
        combined.vstack_mut_owned(df2).map_err(Error::io_from)?;

        // Batch -> Row transition must not duplicate rows from already-yielded batch
        let mut res = PolarsQueryResult::from_data_frame(combined.clone());
        assert!(res.current_row().is_none());
        assert!(res.current_typed_row().is_none());
        assert!(res.current_batch().is_none());

        let batch = res.next_batch().await?.expect("first batch");
        assert_eq!(batch.num_rows(), 2);
        assert!(res.current_batch().is_some());
        assert!(res.current_row().is_none());
        assert!(res.current_typed_row().is_none());

        let row = res.next().await?.expect("first row of second batch");
        assert_eq!(row.get::<i64>(0)?, 30);
        assert!(res.current_row().is_some());
        assert!(res.current_typed_row().is_some());
        assert!(res.current_batch().is_none());

        // Switching to batch iteration mid-batch must return Decode error without losing unread rows
        let err = res
            .next_batch()
            .await
            .expect_err("mid-batch switch must fail");
        assert!(matches!(err.kind(), rsql_driver::ErrorKind::Decode(_)));

        // Unread row 1 of second batch is still intact
        let row2 = res.next().await?.expect("second row of second batch");
        assert_eq!(row2.get::<i64>(0)?, 40);
        // At last row of batch, switching to next_batch succeeds and returns None (exhausted)
        assert!(res.next_batch().await?.is_none());
        assert!(res.current_row().is_none());
        assert!(res.current_typed_row().is_none());
        assert!(res.current_batch().is_none());

        // Row -> Batch transition at exact batch boundary yields the next batch cleanly
        let mut res2 = PolarsQueryResult::from_data_frame(combined);
        assert_eq!(res2.next().await?.expect("row 0").get::<i64>(0)?, 10);
        assert_eq!(res2.next().await?.expect("row 1").get::<i64>(0)?, 20);
        let batch2 = res2.next_batch().await?.expect("second batch");
        assert_eq!(batch2.num_rows(), 2);
        assert!(res2.current_batch().is_some());
        assert!(res2.current_row().is_none());
        assert!(res2.next().await?.is_none());
        Ok(())
    }

    #[test]
    fn test_small_unsigned_accessors() {
        let u8s = Series::new("u8".into(), &[1u8, u8::MAX]);
        let u16s = Series::new("u16".into(), &[1u16, u16::MAX]);
        assert!(matches!(
            PolarsColumnAccessor::from_series(u8s),
            PolarsColumnAccessor::U8(_)
        ));
        assert!(matches!(
            PolarsColumnAccessor::from_series(u16s),
            PolarsColumnAccessor::U16(_)
        ));
    }

    #[tokio::test]
    async fn test_fixed_size_array_out_of_range_temporal_no_panic() -> Result<()> {
        use polars::prelude::{IntoSeries, StructChunked};

        let date_inner = Series::new("d".into(), &[i32::MAX])
            .cast(&DataType::Date)
            .expect("date");
        let dt_inner = Series::new("dt".into(), &[i64::MAX])
            .cast(&DataType::Datetime(TimeUnit::Milliseconds, None))
            .expect("dt");
        let time_inner = Series::new("t".into(), &[-1i64])
            .cast(&DataType::Time)
            .expect("time");

        let date_arr = Series::new("arr_date".into(), &[date_inner])
            .cast(&DataType::Array(Box::new(DataType::Date), 1))
            .expect("array date");
        let dt_arr = Series::new("arr_dt".into(), &[dt_inner])
            .cast(&DataType::Array(
                Box::new(DataType::Datetime(TimeUnit::Milliseconds, None)),
                1,
            ))
            .expect("array dt");
        let time_arr = Series::new("arr_time".into(), &[time_inner])
            .cast(&DataType::Array(Box::new(DataType::Time), 1))
            .expect("array time");
        let list_of_arr = Series::new("list_arr".into(), std::slice::from_ref(&date_arr));
        let struct_of_arr =
            StructChunked::from_series("struct_arr".into(), 1, [dt_arr.clone()].iter())
                .expect("struct")
                .into_series();

        let df = DataFrame::new_infer_height(vec![
            Column::from(date_arr),
            Column::from(dt_arr),
            Column::from(time_arr),
            Column::from(list_of_arr),
            Column::from(struct_of_arr),
        ])
        .expect("df");

        let mut res = PolarsQueryResult::from_data_frame(df);
        let row = res.next().await?.expect("row 0");
        assert_eq!(row.get_ref(0)?.to_owned(), Value::Array(vec![Value::Null]));
        assert_eq!(row.get_ref(1)?.to_owned(), Value::Array(vec![Value::Null]));
        assert_eq!(row.get_ref(2)?.to_owned(), Value::Array(vec![Value::Null]));
        assert_eq!(
            row.get_ref(3)?.to_owned(),
            Value::Array(vec![Value::Array(vec![Value::Null])])
        );
        let mut expected_map = indexmap::IndexMap::new();
        expected_map.insert(
            Value::String("arr_dt".to_string()),
            Value::Array(vec![Value::Null]),
        );
        assert_eq!(row.get_ref(4)?.to_owned(), Value::map(expected_map));
        assert!(res.next().await?.is_none());
        Ok(())
    }
}
