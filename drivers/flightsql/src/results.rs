use arrow_array::cast::__private::{DataType as ArrowDataType, TimeUnit};
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Date32Array, Date64Array, Float32Array,
    Float64Array, Int8Array, Int16Array, Int32Array, Int64Array, LargeBinaryArray,
    LargeStringArray, RecordBatch, StringArray, Time32MillisecondArray, Time32SecondArray,
    Time64MicrosecondArray, Time64NanosecondArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array,
};
use arrow_flight::Ticket;
use arrow_flight::decode::FlightRecordBatchStream;
use arrow_flight::sql::client::FlightSqlServiceClient;
use futures_util::Stream;
use jiff::civil::{Date, DateTime, Time};
use jiff::{SignedDuration, Span};
use rsql_driver::{
    BoolColumn, BytesColumn, ColumnBatch, ColumnData, DataType, DynamicColumn, Error, FromSql,
    NullBuffer, QueryResult, Result, ResultSchema, Row, StrColumn, TypedQueryResult, ValueRef,
};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tonic::transport::Channel;

const EPOCH_DATE: Date = Date::constant(1970, 1, 1);
const EPOCH_DATETIME: DateTime = DateTime::constant(1970, 1, 1, 0, 0, 0, 0);

pub(crate) const fn arrow_to_rsql_data_type(data_type: &ArrowDataType) -> DataType {
    match data_type {
        ArrowDataType::Null => DataType::Null,
        ArrowDataType::Boolean => DataType::Bool,
        ArrowDataType::Int8 => DataType::I8,
        ArrowDataType::Int16 => DataType::I16,
        ArrowDataType::Int32 => DataType::I32,
        ArrowDataType::Int64 => DataType::I64,
        ArrowDataType::UInt8 => DataType::U8,
        ArrowDataType::UInt16 => DataType::U16,
        ArrowDataType::UInt32 => DataType::U32,
        ArrowDataType::UInt64 => DataType::U64,
        ArrowDataType::Float32 => DataType::F32,
        ArrowDataType::Float64 => DataType::F64,
        ArrowDataType::Utf8 | ArrowDataType::LargeUtf8 => DataType::Str,
        ArrowDataType::Binary | ArrowDataType::LargeBinary => DataType::Bytes,
        ArrowDataType::Date32 | ArrowDataType::Date64 => DataType::Date,
        ArrowDataType::Time32(_) | ArrowDataType::Time64(_) => DataType::Time,
        ArrowDataType::Timestamp(_, _) => DataType::DateTime,
        _ => DataType::Unknown,
    }
}

/// Pre-downcast Arrow column (O(1) `Arc` refcount bump per batch, ZERO per-cell downcasting,
/// ZERO data copy).
#[derive(Debug)]
enum TypedArrowColumn {
    Null(usize),
    Bool(BooleanArray),
    I8(Int8Array),
    I16(Int16Array),
    I32(Int32Array),
    I64(Int64Array),
    U8(UInt8Array),
    U16(UInt16Array),
    U32(UInt32Array),
    U64(UInt64Array),
    F32(Float32Array),
    F64(Float64Array),
    Utf8(StringArray),
    LargeUtf8(LargeStringArray),
    Binary(BinaryArray),
    LargeBinary(LargeBinaryArray),
    Date32(Date32Array),
    Date64(Date64Array),
    Time32Sec(Time32SecondArray),
    Time32Ms(Time32MillisecondArray),
    Time64Us(Time64MicrosecondArray),
    Time64Ns(Time64NanosecondArray),
    TsSec(TimestampSecondArray),
    TsMs(TimestampMillisecondArray),
    TsUs(TimestampMicrosecondArray),
    TsNs(TimestampNanosecondArray),
}

fn downcast_clone<T: Array + Clone + 'static>(column: &ArrayRef) -> Result<T> {
    let array_type_name = std::any::type_name::<T>();
    column
        .as_any()
        .downcast_ref::<T>()
        .cloned()
        .ok_or_else(|| Error::io(format!("Failed to downcast {array_type_name} array")))
}

impl TypedArrowColumn {
    fn from_array(column: &ArrayRef) -> Result<Self> {
        let data_type = column.data_type();
        match data_type {
            ArrowDataType::Null => Ok(Self::Null(column.len())),
            ArrowDataType::Boolean => Ok(Self::Bool(downcast_clone(column)?)),
            ArrowDataType::Int8 => Ok(Self::I8(downcast_clone(column)?)),
            ArrowDataType::Int16 => Ok(Self::I16(downcast_clone(column)?)),
            ArrowDataType::Int32 => Ok(Self::I32(downcast_clone(column)?)),
            ArrowDataType::Int64 => Ok(Self::I64(downcast_clone(column)?)),
            ArrowDataType::UInt8 => Ok(Self::U8(downcast_clone(column)?)),
            ArrowDataType::UInt16 => Ok(Self::U16(downcast_clone(column)?)),
            ArrowDataType::UInt32 => Ok(Self::U32(downcast_clone(column)?)),
            ArrowDataType::UInt64 => Ok(Self::U64(downcast_clone(column)?)),
            ArrowDataType::Float32 => Ok(Self::F32(downcast_clone(column)?)),
            ArrowDataType::Float64 => Ok(Self::F64(downcast_clone(column)?)),
            ArrowDataType::Utf8 => Ok(Self::Utf8(downcast_clone(column)?)),
            ArrowDataType::LargeUtf8 => Ok(Self::LargeUtf8(downcast_clone(column)?)),
            ArrowDataType::Binary => Ok(Self::Binary(downcast_clone(column)?)),
            ArrowDataType::LargeBinary => Ok(Self::LargeBinary(downcast_clone(column)?)),
            ArrowDataType::Date32 => Ok(Self::Date32(downcast_clone(column)?)),
            ArrowDataType::Date64 => Ok(Self::Date64(downcast_clone(column)?)),
            ArrowDataType::Time32(TimeUnit::Second) => Ok(Self::Time32Sec(downcast_clone(column)?)),
            ArrowDataType::Time32(TimeUnit::Millisecond) => {
                Ok(Self::Time32Ms(downcast_clone(column)?))
            }
            ArrowDataType::Time64(TimeUnit::Microsecond) => {
                Ok(Self::Time64Us(downcast_clone(column)?))
            }
            ArrowDataType::Time64(TimeUnit::Nanosecond) => {
                Ok(Self::Time64Ns(downcast_clone(column)?))
            }
            ArrowDataType::Timestamp(TimeUnit::Second, _) => {
                Ok(Self::TsSec(downcast_clone(column)?))
            }
            ArrowDataType::Timestamp(TimeUnit::Millisecond, _) => {
                Ok(Self::TsMs(downcast_clone(column)?))
            }
            ArrowDataType::Timestamp(TimeUnit::Microsecond, _) => {
                Ok(Self::TsUs(downcast_clone(column)?))
            }
            ArrowDataType::Timestamp(TimeUnit::Nanosecond, _) => {
                Ok(Self::TsNs(downcast_clone(column)?))
            }
            _ => Err(Error::io(format!("Unsupported data type: {data_type:?}"))),
        }
    }

    fn project_nulls<A: Array>(arr: &A) -> Option<NullBuffer<'_>> {
        arr.nulls().map(|nulls| NullBuffer::Bitmap {
            bytes: nulls.buffer().as_slice(),
            offset: nulls.inner().offset(),
            len: nulls.len(),
        })
    }

    fn as_column_data(&self) -> ColumnData<'_> {
        match self {
            Self::Null(len) => ColumnData::Null { len: *len },
            Self::Bool(arr) => ColumnData::Bool(BoolColumn::Bitmap {
                bytes: arr.values().inner().as_slice(),
                offset: arr.values().offset(),
                len: arr.len(),
                nulls: Self::project_nulls(arr),
            }),
            Self::I8(arr) => ColumnData::I8 {
                values: arr.values().as_ref(),
                nulls: Self::project_nulls(arr),
            },
            Self::I16(arr) => ColumnData::I16 {
                values: arr.values().as_ref(),
                nulls: Self::project_nulls(arr),
            },
            Self::I32(arr) => ColumnData::I32 {
                values: arr.values().as_ref(),
                nulls: Self::project_nulls(arr),
            },
            Self::I64(arr) => ColumnData::I64 {
                values: arr.values().as_ref(),
                nulls: Self::project_nulls(arr),
            },
            Self::U8(arr) => ColumnData::U8 {
                values: arr.values().as_ref(),
                nulls: Self::project_nulls(arr),
            },
            Self::U16(arr) => ColumnData::U16 {
                values: arr.values().as_ref(),
                nulls: Self::project_nulls(arr),
            },
            Self::U32(arr) => ColumnData::U32 {
                values: arr.values().as_ref(),
                nulls: Self::project_nulls(arr),
            },
            Self::U64(arr) => ColumnData::U64 {
                values: arr.values().as_ref(),
                nulls: Self::project_nulls(arr),
            },
            Self::F32(arr) => ColumnData::F32 {
                values: arr.values().as_ref(),
                nulls: Self::project_nulls(arr),
            },
            Self::F64(arr) => ColumnData::F64 {
                values: arr.values().as_ref(),
                nulls: Self::project_nulls(arr),
            },
            Self::Utf8(arr) => ColumnData::Str(StrColumn::Offsets32 {
                offsets: arr.offsets().as_ref(),
                data: arr.value_data(),
                nulls: Self::project_nulls(arr),
            }),
            Self::LargeUtf8(arr) => ColumnData::Str(StrColumn::Offsets64 {
                offsets: arr.offsets().as_ref(),
                data: arr.value_data(),
                nulls: Self::project_nulls(arr),
            }),
            Self::Binary(arr) => ColumnData::Bytes(BytesColumn::Offsets32 {
                offsets: arr.offsets().as_ref(),
                data: arr.value_data(),
                nulls: Self::project_nulls(arr),
            }),
            Self::LargeBinary(arr) => ColumnData::Bytes(BytesColumn::Offsets64 {
                offsets: arr.offsets().as_ref(),
                data: arr.value_data(),
                nulls: Self::project_nulls(arr),
            }),
            Self::Date32(_)
            | Self::Date64(_)
            | Self::Time32Sec(_)
            | Self::Time32Ms(_)
            | Self::Time64Us(_)
            | Self::Time64Ns(_)
            | Self::TsSec(_)
            | Self::TsMs(_)
            | Self::TsUs(_)
            | Self::TsNs(_) => ColumnData::Dynamic(self),
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "dispatches every pre-downcast TypedArrowColumn variant to ValueRef"
    )]
    fn get_value_ref(&self, row_index: usize) -> Result<ValueRef<'_>> {
        if row_index >= self.len() {
            return Err(Error::decode(format!(
                "row index {row_index} out of bounds"
            )));
        }

        macro_rules! read_arr {
            ($arr:expr, $variant:ident) => {{
                if $arr.is_null(row_index) {
                    Ok(ValueRef::Null)
                } else {
                    Ok(ValueRef::$variant($arr.value(row_index)))
                }
            }};
        }

        match self {
            Self::Null(_) => Ok(ValueRef::Null),
            Self::Bool(arr) => read_arr!(arr, Bool),
            Self::I8(arr) => read_arr!(arr, I8),
            Self::I16(arr) => read_arr!(arr, I16),
            Self::I32(arr) => read_arr!(arr, I32),
            Self::I64(arr) => read_arr!(arr, I64),
            Self::U8(arr) => read_arr!(arr, U8),
            Self::U16(arr) => read_arr!(arr, U16),
            Self::U32(arr) => read_arr!(arr, U32),
            Self::U64(arr) => read_arr!(arr, U64),
            Self::F32(arr) => read_arr!(arr, F32),
            Self::F64(arr) => read_arr!(arr, F64),
            Self::Utf8(arr) => read_arr!(arr, Str),
            Self::LargeUtf8(arr) => read_arr!(arr, Str),
            Self::Binary(arr) => read_arr!(arr, Bytes),
            Self::LargeBinary(arr) => read_arr!(arr, Bytes),
            Self::Date32(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let span = Span::new()
                    .try_days(arr.value(row_index))
                    .map_err(|error| Error::decode(error.to_string()))?;
                let date = EPOCH_DATE
                    .checked_add(span)
                    .map_err(|error| Error::decode(error.to_string()))?;
                Ok(ValueRef::Date(date))
            }
            Self::Date64(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let span = Span::new()
                    .try_milliseconds(arr.value(row_index))
                    .map_err(|error| Error::decode(error.to_string()))?;
                let date = EPOCH_DATE
                    .checked_add(span)
                    .map_err(|error| Error::decode(error.to_string()))?;
                Ok(ValueRef::Date(date))
            }
            Self::Time32Sec(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let time = Time::MIN + SignedDuration::from_secs(i64::from(arr.value(row_index)));
                Ok(ValueRef::Time(time))
            }
            Self::Time32Ms(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let time = Time::MIN + SignedDuration::from_millis(i64::from(arr.value(row_index)));
                Ok(ValueRef::Time(time))
            }
            Self::Time64Us(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let time = Time::MIN + SignedDuration::from_micros(arr.value(row_index));
                Ok(ValueRef::Time(time))
            }
            Self::Time64Ns(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let time = Time::MIN + SignedDuration::from_nanos(arr.value(row_index));
                Ok(ValueRef::Time(time))
            }
            Self::TsSec(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let span = Span::new()
                    .try_seconds(arr.value(row_index))
                    .map_err(|error| Error::decode(error.to_string()))?;
                let dt = EPOCH_DATETIME
                    .checked_add(span)
                    .map_err(|error| Error::decode(error.to_string()))?;
                Ok(ValueRef::DateTime(dt))
            }
            Self::TsMs(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let span = Span::new()
                    .try_milliseconds(arr.value(row_index))
                    .map_err(|error| Error::decode(error.to_string()))?;
                let dt = EPOCH_DATETIME
                    .checked_add(span)
                    .map_err(|error| Error::decode(error.to_string()))?;
                Ok(ValueRef::DateTime(dt))
            }
            Self::TsUs(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let span = Span::new()
                    .try_microseconds(arr.value(row_index))
                    .map_err(|error| Error::decode(error.to_string()))?;
                let dt = EPOCH_DATETIME
                    .checked_add(span)
                    .map_err(|error| Error::decode(error.to_string()))?;
                Ok(ValueRef::DateTime(dt))
            }
            Self::TsNs(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let dt = EPOCH_DATETIME + SignedDuration::from_nanos(arr.value(row_index));
                Ok(ValueRef::DateTime(dt))
            }
        }
    }

    #[inline]
    fn check_bounds(&self, row_index: usize) -> Result<()> {
        if row_index >= self.len() {
            Err(Error::decode(format!(
                "row index {row_index} out of bounds"
            )))
        } else {
            Ok(())
        }
    }

    #[inline]
    fn get_bool_at(&self, row_index: usize) -> Result<Option<bool>> {
        self.check_bounds(row_index)?;
        if let Self::Bool(arr) = self {
            return Ok((!arr.is_null(row_index)).then(|| arr.value(row_index)));
        }
        match self.get_value_ref(row_index)? {
            ValueRef::Null => Ok(None),
            value => bool::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_i32_at(&self, row_index: usize) -> Result<Option<i32>> {
        self.check_bounds(row_index)?;
        match self {
            Self::I32(arr) => Ok((!arr.is_null(row_index)).then(|| arr.value(row_index))),
            Self::I16(arr) => {
                Ok((!arr.is_null(row_index)).then(|| i32::from(arr.value(row_index))))
            }
            Self::I8(arr) => Ok((!arr.is_null(row_index)).then(|| i32::from(arr.value(row_index)))),
            Self::U16(arr) => {
                Ok((!arr.is_null(row_index)).then(|| i32::from(arr.value(row_index))))
            }
            Self::U8(arr) => Ok((!arr.is_null(row_index)).then(|| i32::from(arr.value(row_index)))),
            _ => match self.get_value_ref(row_index)? {
                ValueRef::Null => Ok(None),
                value => i32::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_i64_at(&self, row_index: usize) -> Result<Option<i64>> {
        self.check_bounds(row_index)?;
        match self {
            Self::I64(arr) => Ok((!arr.is_null(row_index)).then(|| arr.value(row_index))),
            Self::I32(arr) => {
                Ok((!arr.is_null(row_index)).then(|| i64::from(arr.value(row_index))))
            }
            Self::I16(arr) => {
                Ok((!arr.is_null(row_index)).then(|| i64::from(arr.value(row_index))))
            }
            Self::I8(arr) => Ok((!arr.is_null(row_index)).then(|| i64::from(arr.value(row_index)))),
            Self::U32(arr) => {
                Ok((!arr.is_null(row_index)).then(|| i64::from(arr.value(row_index))))
            }
            Self::U16(arr) => {
                Ok((!arr.is_null(row_index)).then(|| i64::from(arr.value(row_index))))
            }
            Self::U8(arr) => Ok((!arr.is_null(row_index)).then(|| i64::from(arr.value(row_index)))),
            _ => match self.get_value_ref(row_index)? {
                ValueRef::Null => Ok(None),
                value => i64::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_f32_at(&self, row_index: usize) -> Result<Option<f32>> {
        self.check_bounds(row_index)?;
        if let Self::F32(arr) = self {
            return Ok((!arr.is_null(row_index)).then(|| arr.value(row_index)));
        }
        match self.get_value_ref(row_index)? {
            ValueRef::Null => Ok(None),
            value => f32::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_f64_at(&self, row_index: usize) -> Result<Option<f64>> {
        self.check_bounds(row_index)?;
        match self {
            Self::F64(arr) => Ok((!arr.is_null(row_index)).then(|| arr.value(row_index))),
            Self::F32(arr) => {
                Ok((!arr.is_null(row_index)).then(|| f64::from(arr.value(row_index))))
            }
            _ => match self.get_value_ref(row_index)? {
                ValueRef::Null => Ok(None),
                value => f64::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_str_at(&self, row_index: usize) -> Result<Option<&str>> {
        self.check_bounds(row_index)?;
        match self {
            Self::Utf8(arr) => Ok((!arr.is_null(row_index)).then(|| arr.value(row_index))),
            Self::LargeUtf8(arr) => Ok((!arr.is_null(row_index)).then(|| arr.value(row_index))),
            _ => match self.get_value_ref(row_index)? {
                ValueRef::Null => Ok(None),
                value => <&str>::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_bytes_at(&self, row_index: usize) -> Result<Option<&[u8]>> {
        self.check_bounds(row_index)?;
        match self {
            Self::Binary(arr) => Ok((!arr.is_null(row_index)).then(|| arr.value(row_index))),
            Self::LargeBinary(arr) => Ok((!arr.is_null(row_index)).then(|| arr.value(row_index))),
            _ => match self.get_value_ref(row_index)? {
                ValueRef::Null => Ok(None),
                value => <&[u8]>::from_value_ref(value).map(Some),
            },
        }
    }
}

impl DynamicColumn for TypedArrowColumn {
    fn len(&self) -> usize {
        match self {
            Self::Null(len) => *len,
            Self::Bool(arr) => arr.len(),
            Self::I8(arr) => arr.len(),
            Self::I16(arr) => arr.len(),
            Self::I32(arr) => arr.len(),
            Self::I64(arr) => arr.len(),
            Self::U8(arr) => arr.len(),
            Self::U16(arr) => arr.len(),
            Self::U32(arr) => arr.len(),
            Self::U64(arr) => arr.len(),
            Self::F32(arr) => arr.len(),
            Self::F64(arr) => arr.len(),
            Self::Utf8(arr) => arr.len(),
            Self::LargeUtf8(arr) => arr.len(),
            Self::Binary(arr) => arr.len(),
            Self::LargeBinary(arr) => arr.len(),
            Self::Date32(arr) => arr.len(),
            Self::Date64(arr) => arr.len(),
            Self::Time32Sec(arr) => arr.len(),
            Self::Time32Ms(arr) => arr.len(),
            Self::Time64Us(arr) => arr.len(),
            Self::Time64Ns(arr) => arr.len(),
            Self::TsSec(arr) => arr.len(),
            Self::TsMs(arr) => arr.len(),
            Self::TsUs(arr) => arr.len(),
            Self::TsNs(arr) => arr.len(),
        }
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.get_value_ref(index)
    }
}

/// Zero-copy [`ColumnBatch`] adapter wrapping a single Arrow [`RecordBatch`].
#[derive(Debug)]
pub(crate) struct ArrowColumnBatch {
    schema: Arc<ResultSchema>,
    columns: Vec<TypedArrowColumn>,
    num_rows: usize,
}

impl ArrowColumnBatch {
    pub(crate) fn from_record_batch(
        schema: Arc<ResultSchema>,
        batch: &RecordBatch,
    ) -> Result<Self> {
        let mut columns = Vec::with_capacity(batch.num_columns());
        for col in batch.columns() {
            columns.push(TypedArrowColumn::from_array(col)?);
        }
        Ok(Self {
            schema,
            columns,
            num_rows: batch.num_rows(),
        })
    }

    fn get_value_ref(&self, col_index: usize, row_index: usize) -> Result<ValueRef<'_>> {
        let col = self
            .columns
            .get(col_index)
            .ok_or_else(|| Error::decode(format!("column index {col_index} out of bounds")))?;
        col.get_value_ref(row_index)
    }

    #[inline]
    fn col(&self, col_index: usize) -> Result<&TypedArrowColumn> {
        self.columns
            .get(col_index)
            .ok_or_else(|| Error::decode(format!("column index {col_index} out of bounds")))
    }
}

impl ColumnBatch for ArrowColumnBatch {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn num_rows(&self) -> usize {
        self.num_rows
    }

    fn column(&self, index: usize) -> Result<ColumnData<'_>> {
        self.columns
            .get(index)
            .map(TypedArrowColumn::as_column_data)
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))
    }
}

/// Zero-copy [`Row`] cursor positioned over a single row inside an Arrow record batch.
#[derive(Debug)]
pub struct ArrowBatchCursor {
    batch: ArrowColumnBatch,
    row_index: usize,
}

impl Row for ArrowBatchCursor {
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
        self.batch.get_value_ref(index, self.row_index)
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        self.batch.col(index)?.get_bool_at(self.row_index)
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        self.batch.col(index)?.get_i32_at(self.row_index)
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        self.batch.col(index)?.get_i64_at(self.row_index)
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        self.batch.col(index)?.get_f32_at(self.row_index)
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        self.batch.col(index)?.get_f64_at(self.row_index)
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        self.batch.col(index)?.get_str_at(self.row_index)
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        self.batch.col(index)?.get_bytes_at(self.row_index)
    }
}

type EndpointFuture = Pin<Box<dyn Future<Output = Result<FlightRecordBatchStream>> + Send>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CursorState {
    Unstarted,
    Row,
    Batch,
}

/// Streaming `FlightSQL` query result that pulls one Arrow [`RecordBatch`] at a time across all
/// endpoints, exposing both zero-copy [`Row`] iteration and native zero-copy [`ColumnBatch`]es.
pub struct FlightSqlQueryResult {
    schema: Arc<ResultSchema>,
    client: FlightSqlServiceClient<Channel>,
    active_stream: Option<FlightRecordBatchStream>,
    remaining_tickets: VecDeque<Ticket>,
    connecting_endpoint: Option<EndpointFuture>,
    active: Option<ArrowBatchCursor>,
    state: CursorState,
    done: bool,
}

impl std::fmt::Debug for FlightSqlQueryResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlightSqlQueryResult")
            .field("schema", &self.schema)
            .field("remaining_tickets", &self.remaining_tickets.len())
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl FlightSqlQueryResult {
    pub(crate) const fn new(
        schema: Arc<ResultSchema>,
        client: FlightSqlServiceClient<Channel>,
        first_stream: Option<FlightRecordBatchStream>,
        remaining_tickets: VecDeque<Ticket>,
    ) -> Self {
        Self {
            schema,
            client,
            active_stream: first_stream,
            remaining_tickets,
            connecting_endpoint: None,
            active: None,
            state: CursorState::Unstarted,
            done: false,
        }
    }

    fn poll_next_batch(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<ArrowColumnBatch>>> {
        if self.done {
            return Poll::Ready(Ok(None));
        }

        loop {
            if let Some(stream) = &mut self.active_stream {
                match Pin::new(stream).poll_next(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Some(Ok(batch))) => {
                        if batch.num_rows() == 0 {
                            continue;
                        }
                        let wrapped =
                            ArrowColumnBatch::from_record_batch(Arc::clone(&self.schema), &batch)?;
                        return Poll::Ready(Ok(Some(wrapped)));
                    }
                    Poll::Ready(Some(Err(error))) => {
                        self.active_stream = None;
                        self.done = true;
                        return Poll::Ready(Err(Error::io(error.to_string())));
                    }
                    Poll::Ready(None) => {
                        self.active_stream = None;
                    }
                }
            }

            let fut = if let Some(fut) = &mut self.connecting_endpoint {
                fut
            } else {
                let Some(ticket) = self.remaining_tickets.pop_front() else {
                    self.done = true;
                    return Poll::Ready(Ok(None));
                };
                let mut client = self.client.clone();
                self.connecting_endpoint.insert(Box::pin(async move {
                    client.do_get(ticket).await.map_err(Error::io_from)
                }))
            };

            match fut.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => {
                    self.connecting_endpoint = None;
                    self.done = true;
                    return Poll::Ready(Err(error));
                }
                Poll::Ready(Ok(stream)) => {
                    self.connecting_endpoint = None;
                    self.active_stream = Some(stream);
                }
            }
        }
    }
}

impl QueryResult for FlightSqlQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(cursor) = &mut this.active {
            if this.state == CursorState::Row {
                let next = cursor.row_index + 1;
                if next < cursor.batch.num_rows() {
                    cursor.row_index = next;
                    return Poll::Ready(Ok(true));
                }
            }
            this.active = None;
            this.state = CursorState::Unstarted;
        }

        let Some(batch) = std::task::ready!(this.poll_next_batch(cx))? else {
            return Poll::Ready(Ok(false));
        };
        this.active = Some(ArrowBatchCursor {
            batch,
            row_index: 0,
        });
        this.state = CursorState::Row;
        Poll::Ready(Ok(true))
    }

    fn current_row(&self) -> Option<&dyn Row> {
        if self.state != CursorState::Row {
            return None;
        }
        self.active.as_ref().map(|cursor| cursor as &dyn Row)
    }

    fn poll_advance_batch(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(cursor) = &this.active
            && this.state == CursorState::Row
            && cursor.row_index + 1 < cursor.batch.num_rows()
        {
            return Poll::Ready(Err(Error::decode(
                "cannot switch from row iteration to batch iteration mid-batch",
            )));
        }
        this.active = None;
        this.state = CursorState::Unstarted;

        let Some(batch) = std::task::ready!(this.poll_next_batch(cx))? else {
            return Poll::Ready(Ok(false));
        };
        this.active = Some(ArrowBatchCursor {
            batch,
            row_index: 0,
        });
        this.state = CursorState::Batch;
        Poll::Ready(Ok(true))
    }

    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        if self.state != CursorState::Batch {
            return None;
        }
        self.active
            .as_ref()
            .map(|cursor| &cursor.batch as &dyn ColumnBatch)
    }
}

impl TypedQueryResult for FlightSqlQueryResult {
    type Row<'r>
        = ArrowBatchCursor
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&ArrowBatchCursor> {
        if self.state != CursorState::Row {
            return None;
        }
        self.active.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::RowExt;

    fn sample_arrow_batch() -> Result<ArrowColumnBatch> {
        let batch = RecordBatch::try_from_iter(vec![
            (
                "id",
                Arc::new(Int64Array::from(vec![Some(10), None, Some(30)])) as ArrayRef,
            ),
            (
                "score",
                Arc::new(Float64Array::from(vec![Some(1.5), Some(2.5), None])) as ArrayRef,
            ),
            (
                "flag",
                Arc::new(BooleanArray::from(vec![Some(true), Some(false), None])) as ArrayRef,
            ),
            (
                "name",
                Arc::new(StringArray::from(vec![Some("Alice"), None, Some("Cara")])) as ArrayRef,
            ),
            (
                "large",
                Arc::new(LargeStringArray::from(vec![
                    Some("big1"),
                    Some("big2"),
                    None,
                ])) as ArrayRef,
            ),
            (
                "bin",
                Arc::new(BinaryArray::from(vec![
                    Some(b"ab".as_slice()),
                    None,
                    Some(b"cd".as_slice()),
                ])) as ArrayRef,
            ),
            (
                "day",
                Arc::new(Date32Array::from(vec![Some(0), None, Some(1)])) as ArrayRef,
            ),
        ])
        .map_err(Error::io_from)?;

        let schema =
            ResultSchema::from_names(["id", "score", "flag", "name", "large", "bin", "day"]);
        ArrowColumnBatch::from_record_batch(schema, &batch)
    }

    #[test]
    fn test_arrow_column_batch_zero_copy_projections() -> Result<()> {
        let col_batch = sample_arrow_batch()?;
        assert_eq!(col_batch.num_rows(), 3);

        assert!(matches!(
            col_batch.column(0)?,
            ColumnData::I64 { values, nulls: Some(_) } if values.len() == 3
        ));
        assert!(matches!(
            col_batch.column(1)?,
            ColumnData::F64 { values, nulls: Some(_) } if values.len() == 3
        ));
        assert!(matches!(
            col_batch.column(2)?,
            ColumnData::Bool(BoolColumn::Bitmap { len: 3, .. })
        ));
        assert!(matches!(
            col_batch.column(3)?,
            ColumnData::Str(StrColumn::Offsets32 { .. })
        ));
        assert!(matches!(
            col_batch.column(4)?,
            ColumnData::Str(StrColumn::Offsets64 { .. })
        ));
        assert!(matches!(
            col_batch.column(5)?,
            ColumnData::Bytes(BytesColumn::Offsets32 { .. })
        ));

        assert_eq!(col_batch.column(0)?.get_value_ref(0)?, ValueRef::I64(10));
        assert_eq!(col_batch.column(0)?.get_value_ref(1)?, ValueRef::Null);
        assert_eq!(col_batch.column(2)?.get_value_ref(0)?, ValueRef::Bool(true));
        assert_eq!(col_batch.column(2)?.get_value_ref(2)?, ValueRef::Null);
        assert_eq!(
            col_batch.column(3)?.get_value_ref(0)?,
            ValueRef::Str("Alice")
        );
        assert_eq!(
            col_batch.column(4)?.get_value_ref(1)?,
            ValueRef::Str("big2")
        );
        assert_eq!(
            col_batch.column(5)?.get_value_ref(2)?,
            ValueRef::Bytes(b"cd")
        );
        assert_eq!(
            col_batch.column(6)?.get_value_ref(0)?,
            ValueRef::Date(Date::constant(1970, 1, 1))
        );
        Ok(())
    }

    #[test]
    fn test_arrow_batch_cursor_row_access() -> Result<()> {
        let mut cursor = ArrowBatchCursor {
            batch: sample_arrow_batch()?,
            row_index: 0,
        };
        assert_eq!(cursor.get::<i64>(0)?, 10);
        assert_eq!(cursor.get::<&str>(3)?, "Alice");
        assert_eq!(cursor.get::<&[u8]>(5)?, b"ab");

        cursor.row_index = 1;
        assert_eq!(cursor.get::<Option<i64>>(0)?, None);
        assert_eq!(cursor.get::<Option<&str>>(3)?, None);
        assert_eq!(cursor.get::<&str>(4)?, "big2");
        assert_eq!(cursor.len(), 7);
        assert_eq!(cursor.schema().len(), 7);
        assert!(cursor.get_ref(99).is_err());
        assert!(format!("{cursor:?}").contains("ArrowBatchCursor"));
        Ok(())
    }

    #[test]
    fn test_arrow_to_rsql_data_type_all_variants() {
        let cases = [
            (ArrowDataType::Null, DataType::Null),
            (ArrowDataType::Boolean, DataType::Bool),
            (ArrowDataType::Int8, DataType::I8),
            (ArrowDataType::Int16, DataType::I16),
            (ArrowDataType::Int32, DataType::I32),
            (ArrowDataType::Int64, DataType::I64),
            (ArrowDataType::UInt8, DataType::U8),
            (ArrowDataType::UInt16, DataType::U16),
            (ArrowDataType::UInt32, DataType::U32),
            (ArrowDataType::UInt64, DataType::U64),
            (ArrowDataType::Float32, DataType::F32),
            (ArrowDataType::Float64, DataType::F64),
            (ArrowDataType::Utf8, DataType::Str),
            (ArrowDataType::LargeUtf8, DataType::Str),
            (ArrowDataType::Binary, DataType::Bytes),
            (ArrowDataType::LargeBinary, DataType::Bytes),
            (ArrowDataType::Date32, DataType::Date),
            (ArrowDataType::Date64, DataType::Date),
            (ArrowDataType::Time32(TimeUnit::Second), DataType::Time),
            (ArrowDataType::Time32(TimeUnit::Millisecond), DataType::Time),
            (ArrowDataType::Time64(TimeUnit::Microsecond), DataType::Time),
            (ArrowDataType::Time64(TimeUnit::Nanosecond), DataType::Time),
            (
                ArrowDataType::Timestamp(TimeUnit::Second, None),
                DataType::DateTime,
            ),
            (
                ArrowDataType::Timestamp(TimeUnit::Millisecond, Some("UTC".into())),
                DataType::DateTime,
            ),
            (
                ArrowDataType::Timestamp(TimeUnit::Microsecond, None),
                DataType::DateTime,
            ),
            (
                ArrowDataType::Timestamp(TimeUnit::Nanosecond, None),
                DataType::DateTime,
            ),
            (ArrowDataType::Decimal128(10, 2), DataType::Unknown),
        ];

        for (arrow_ty, expected) in cases {
            assert_eq!(arrow_to_rsql_data_type(&arrow_ty), expected);
        }
    }

    fn scalar_typed_arrow_columns() -> Result<ArrowColumnBatch> {
        let batch = RecordBatch::try_from_iter(vec![
            ("null", Arc::new(arrow_array::NullArray::new(2)) as ArrayRef),
            (
                "bool",
                Arc::new(BooleanArray::from(vec![Some(true), None])) as ArrayRef,
            ),
            (
                "i8",
                Arc::new(Int8Array::from(vec![Some(-8), None])) as ArrayRef,
            ),
            (
                "i16",
                Arc::new(Int16Array::from(vec![Some(-16), None])) as ArrayRef,
            ),
            (
                "i32",
                Arc::new(Int32Array::from(vec![Some(-32), None])) as ArrayRef,
            ),
            (
                "i64",
                Arc::new(Int64Array::from(vec![Some(-64), None])) as ArrayRef,
            ),
            (
                "u8",
                Arc::new(UInt8Array::from(vec![Some(8), None])) as ArrayRef,
            ),
            (
                "u16",
                Arc::new(UInt16Array::from(vec![Some(16), None])) as ArrayRef,
            ),
            (
                "u32",
                Arc::new(UInt32Array::from(vec![Some(32), None])) as ArrayRef,
            ),
            (
                "u64",
                Arc::new(UInt64Array::from(vec![Some(64), None])) as ArrayRef,
            ),
            (
                "f32",
                Arc::new(Float32Array::from(vec![Some(1.5), None])) as ArrayRef,
            ),
            (
                "f64",
                Arc::new(Float64Array::from(vec![Some(2.5), None])) as ArrayRef,
            ),
            (
                "utf8",
                Arc::new(StringArray::from(vec![Some("hi"), None])) as ArrayRef,
            ),
            (
                "large_utf8",
                Arc::new(LargeStringArray::from(vec![Some("big"), None])) as ArrayRef,
            ),
            (
                "bin",
                Arc::new(BinaryArray::from(vec![Some(b"ab".as_slice()), None])) as ArrayRef,
            ),
            (
                "large_bin",
                Arc::new(LargeBinaryArray::from(vec![Some(b"cd".as_slice()), None])) as ArrayRef,
            ),
        ])
        .map_err(Error::io_from)?;

        let names: Vec<String> = batch
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        ArrowColumnBatch::from_record_batch(ResultSchema::from_names(names), &batch)
    }

    fn temporal_typed_arrow_columns() -> Result<ArrowColumnBatch> {
        let batch = RecordBatch::try_from_iter(vec![
            (
                "d32",
                Arc::new(Date32Array::from(vec![Some(1), None])) as ArrayRef,
            ),
            (
                "d64",
                Arc::new(Date64Array::from(vec![Some(86_400_000), None])) as ArrayRef,
            ),
            (
                "t32s",
                Arc::new(Time32SecondArray::from(vec![Some(3661), None])) as ArrayRef,
            ),
            (
                "t32ms",
                Arc::new(Time32MillisecondArray::from(vec![Some(3_661_500), None])) as ArrayRef,
            ),
            (
                "t64us",
                Arc::new(Time64MicrosecondArray::from(vec![
                    Some(3_661_000_500),
                    None,
                ])) as ArrayRef,
            ),
            (
                "t64ns",
                Arc::new(Time64NanosecondArray::from(vec![
                    Some(3_661_000_000_500),
                    None,
                ])) as ArrayRef,
            ),
            (
                "ts_s",
                Arc::new(TimestampSecondArray::from(vec![Some(60), None])) as ArrayRef,
            ),
            (
                "ts_ms",
                Arc::new(TimestampMillisecondArray::from(vec![Some(60_500), None])) as ArrayRef,
            ),
            (
                "ts_us",
                Arc::new(TimestampMicrosecondArray::from(vec![
                    Some(60_000_500),
                    None,
                ])) as ArrayRef,
            ),
            (
                "ts_ns",
                Arc::new(TimestampNanosecondArray::from(vec![
                    Some(60_000_000_500),
                    None,
                ])) as ArrayRef,
            ),
        ])
        .map_err(Error::io_from)?;

        let names: Vec<String> = batch
            .schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect();
        ArrowColumnBatch::from_record_batch(ResultSchema::from_names(names), &batch)
    }

    fn column_data_tag(data: &ColumnData<'_>) -> &'static str {
        match data {
            ColumnData::Null { .. } => "null",
            ColumnData::Bool(_) => "bool",
            ColumnData::I8 { .. } => "i8",
            ColumnData::I16 { .. } => "i16",
            ColumnData::I32 { .. } => "i32",
            ColumnData::I64 { .. } => "i64",
            ColumnData::U8 { .. } => "u8",
            ColumnData::U16 { .. } => "u16",
            ColumnData::U32 { .. } => "u32",
            ColumnData::U64 { .. } => "u64",
            ColumnData::F32 { .. } => "f32",
            ColumnData::F64 { .. } => "f64",
            ColumnData::Str(StrColumn::Offsets32 { .. }) => "utf8",
            ColumnData::Str(StrColumn::Offsets64 { .. }) => "large_utf8",
            ColumnData::Bytes(BytesColumn::Offsets32 { .. }) => "bin",
            ColumnData::Bytes(BytesColumn::Offsets64 { .. }) => "large_bin",
            ColumnData::Dynamic(_) => "dynamic",
            _ => "other",
        }
    }

    fn assert_scalar_column_projections(batch: &ArrowColumnBatch) {
        let actual: Vec<&'static str> = (0..16)
            .map(|i| batch.column(i).map(|c| column_data_tag(&c)))
            .collect::<Result<_>>()
            .expect("scalar columns");
        assert_eq!(
            actual,
            vec![
                "null",
                "bool",
                "i8",
                "i16",
                "i32",
                "i64",
                "u8",
                "u16",
                "u32",
                "u64",
                "f32",
                "f64",
                "utf8",
                "large_utf8",
                "bin",
                "large_bin",
            ]
        );
    }

    #[test]
    fn test_scalar_typed_arrow_columns() -> Result<()> {
        let batch = scalar_typed_arrow_columns()?;
        assert_eq!(batch.schema().len(), 16);
        assert_eq!(batch.num_rows(), 2);
        assert_scalar_column_projections(&batch);
        let packed = ColumnData::Str(StrColumn::Packed {
            offsets: &[0, 1],
            data: "x",
            nulls: None,
        });
        assert_eq!(column_data_tag(&packed), "other");

        let expected: [ValueRef<'_>; 16] = [
            ValueRef::Null,
            ValueRef::Bool(true),
            ValueRef::I8(-8),
            ValueRef::I16(-16),
            ValueRef::I32(-32),
            ValueRef::I64(-64),
            ValueRef::U8(8),
            ValueRef::U16(16),
            ValueRef::U32(32),
            ValueRef::U64(64),
            ValueRef::F32(1.5),
            ValueRef::F64(2.5),
            ValueRef::Str("hi"),
            ValueRef::Str("big"),
            ValueRef::Bytes(b"ab"),
            ValueRef::Bytes(b"cd"),
        ];
        for (idx, exp) in expected.iter().enumerate() {
            assert_eq!(batch.columns[idx].len(), 2);
            assert_eq!(&batch.columns[idx].get_ref(0)?, exp);
            assert_eq!(batch.columns[idx].get_ref(1)?, ValueRef::Null);
            assert!(batch.columns[idx].get_ref(2).is_err());
        }
        assert!(batch.column(99).is_err());
        assert!(batch.get_value_ref(99, 0).is_err());
        Ok(())
    }

    #[test]
    fn test_temporal_typed_arrow_columns() -> Result<()> {
        let batch = temporal_typed_arrow_columns()?;
        assert_eq!(batch.schema().len(), 10);

        let expected: [ValueRef<'_>; 10] = [
            ValueRef::Date(Date::constant(1970, 1, 2)),
            ValueRef::Date(Date::constant(1970, 1, 2)),
            ValueRef::Time(Time::constant(1, 1, 1, 0)),
            ValueRef::Time(Time::constant(1, 1, 1, 500_000_000)),
            ValueRef::Time(Time::constant(1, 1, 1, 500_000)),
            ValueRef::Time(Time::constant(1, 1, 1, 500)),
            ValueRef::DateTime(DateTime::constant(1970, 1, 1, 0, 1, 0, 0)),
            ValueRef::DateTime(DateTime::constant(1970, 1, 1, 0, 1, 0, 500_000_000)),
            ValueRef::DateTime(DateTime::constant(1970, 1, 1, 0, 1, 0, 500_000)),
            ValueRef::DateTime(DateTime::constant(1970, 1, 1, 0, 1, 0, 500)),
        ];
        for (idx, exp) in expected.iter().enumerate() {
            assert_eq!(column_data_tag(&batch.column(idx)?), "dynamic");
            assert_eq!(batch.columns[idx].len(), 2);
            assert_eq!(&batch.columns[idx].get_ref(0)?, exp);
            assert_eq!(batch.columns[idx].get_ref(1)?, ValueRef::Null);
            assert!(batch.columns[idx].get_ref(2).is_err());
        }
        Ok(())
    }

    #[test]
    fn test_unsupported_arrow_type_and_downcast_error() {
        let arr: ArrayRef = Arc::new(arrow_array::Decimal128Array::from(vec![1i128]));
        assert!(TypedArrowColumn::from_array(&arr).is_err());
        assert!(downcast_clone::<Int32Array>(&arr).is_err());
    }

    #[test]
    fn test_typed_arrow_column_int_and_bool_getters() -> Result<()> {
        let batch = scalar_typed_arrow_columns()?;
        assert!(batch.columns[0].get_bool_at(99).is_err());
        assert_eq!(batch.columns[0].get_bool_at(0)?, None);
        assert_eq!(batch.columns[1].get_bool_at(0)?, Some(true));
        assert_eq!(batch.columns[1].get_bool_at(1)?, None);
        assert!(batch.columns[12].get_bool_at(0).is_err());

        for idx in [2, 3, 4, 6, 7] {
            assert!(batch.columns[idx].get_i32_at(0)?.is_some());
            assert_eq!(batch.columns[idx].get_i32_at(1)?, None);
        }
        assert_eq!(batch.columns[0].get_i32_at(0)?, None);
        assert_eq!(batch.columns[5].get_i32_at(0)?, Some(-64));

        for idx in [2, 3, 4, 5, 6, 7, 8] {
            assert!(batch.columns[idx].get_i64_at(0)?.is_some());
            assert_eq!(batch.columns[idx].get_i64_at(1)?, None);
        }
        assert_eq!(batch.columns[0].get_i64_at(0)?, None);
        assert_eq!(batch.columns[9].get_i64_at(0)?, Some(64));
        Ok(())
    }

    #[test]
    fn test_typed_arrow_column_float_str_bytes_and_cursor() -> Result<()> {
        let batch = scalar_typed_arrow_columns()?;
        assert_eq!(
            batch.columns[10].get_f32_at(0)?.map(f32::to_bits),
            Some(1.5f32.to_bits())
        );
        assert_eq!(batch.columns[0].get_f32_at(0)?, None);
        assert_eq!(
            batch.columns[2].get_f32_at(0)?.map(f32::to_bits),
            Some((-8.0f32).to_bits())
        );
        assert_eq!(
            batch.columns[10].get_f64_at(0)?.map(f64::to_bits),
            Some(1.5f64.to_bits())
        );
        assert_eq!(
            batch.columns[11].get_f64_at(0)?.map(f64::to_bits),
            Some(2.5f64.to_bits())
        );
        assert_eq!(batch.columns[0].get_f64_at(0)?, None);
        assert_eq!(
            batch.columns[2].get_f64_at(0)?.map(f64::to_bits),
            Some((-8.0f64).to_bits())
        );

        assert_eq!(batch.columns[12].get_str_at(0)?, Some("hi"));
        assert_eq!(batch.columns[13].get_str_at(0)?, Some("big"));
        assert_eq!(batch.columns[0].get_str_at(0)?, None);
        assert!(batch.columns[1].get_str_at(0).is_err());

        assert_eq!(batch.columns[14].get_bytes_at(0)?, Some(b"ab".as_slice()));
        assert_eq!(batch.columns[15].get_bytes_at(0)?, Some(b"cd".as_slice()));
        assert_eq!(batch.columns[0].get_bytes_at(0)?, None);
        assert!(batch.columns[1].get_bytes_at(0).is_err());

        let cursor = ArrowBatchCursor {
            batch,
            row_index: 0,
        };
        assert_eq!(cursor.get_bool(1)?, Some(true));
        assert_eq!(
            cursor.get_f32(10)?.map(f32::to_bits),
            Some(1.5f32.to_bits())
        );
        assert_eq!(
            cursor.get_f64(11)?.map(f64::to_bits),
            Some(2.5f64.to_bits())
        );
        assert!(cursor.get_bool(99).is_err());
        Ok(())
    }

    #[test]
    fn test_temporal_arrow_column_overflow_errors() {
        let err_cols: Vec<TypedArrowColumn> = vec![
            TypedArrowColumn::Date32(Date32Array::from(vec![Some(i32::MAX), Some(3_000_000)])),
            TypedArrowColumn::Date64(Date64Array::from(vec![
                Some(i64::MAX),
                Some(3_000_000i64 * 86_400_000),
            ])),
            TypedArrowColumn::TsSec(TimestampSecondArray::from(vec![
                Some(i64::MAX),
                Some(300_000_000_000),
            ])),
            TypedArrowColumn::TsMs(TimestampMillisecondArray::from(vec![
                Some(i64::MAX),
                Some(300_000_000_000_000),
            ])),
            TypedArrowColumn::TsUs(TimestampMicrosecondArray::from(vec![
                Some(i64::MAX),
                Some(300_000_000_000_000_000),
            ])),
        ];
        for col in &err_cols {
            for row in 0..col.len() {
                assert!(col.get_value_ref(row).is_err());
            }
        }
        // Negative/extreme values for Time32/Time64/TsNs
        let extra_cols: Vec<TypedArrowColumn> = vec![
            TypedArrowColumn::Time32Sec(Time32SecondArray::from(vec![Some(i32::MIN)])),
            TypedArrowColumn::Time32Ms(Time32MillisecondArray::from(vec![Some(i32::MIN)])),
            TypedArrowColumn::Time64Ns(Time64NanosecondArray::from(vec![Some(i64::MIN)])),
            TypedArrowColumn::TsNs(TimestampNanosecondArray::from(vec![Some(i64::MIN)])),
        ];
        for col in &extra_cols {
            drop(col.get_value_ref(0));
        }
    }

    #[tokio::test]
    async fn empty_wire_batches_do_not_end_the_stream() -> Result<()> {
        use rsql_driver::QueryResultExt;
        let batch =
            RecordBatch::try_from_iter([("id", Arc::new(Int32Array::from(vec![17])) as ArrayRef)])
                .expect("batch");
        let empty = RecordBatch::new_empty(batch.schema());
        let messages =
            arrow_flight::utils::batches_to_flight_data(&batch.schema(), [&empty, &batch])
                .expect("IPC");
        let stream = FlightRecordBatchStream::new_from_flight_data(futures_util::stream::iter(
            messages.into_iter().map(Ok),
        ));
        let channel = Channel::from_static("http://localhost:1").connect_lazy();
        let schema = ResultSchema::from_names(vec!["id".to_string()]);
        let mut rows = FlightSqlQueryResult::new(
            schema,
            FlightSqlServiceClient::new(channel),
            Some(stream),
            VecDeque::new(),
        );
        assert_eq!(
            rows.next().await?.expect("row").get_ref(0)?,
            ValueRef::I32(17)
        );
        assert!(rows.next().await?.is_none());
        Ok(())
    }
}
