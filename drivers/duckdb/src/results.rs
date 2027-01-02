use duckdb::arrow::array::{
    Array, ArrayRef, BinaryArray, BinaryViewArray, BooleanArray, Date32Array, Date64Array,
    Decimal128Array, Decimal256Array, FixedSizeBinaryArray, Float32Array, Float64Array, Int8Array,
    Int16Array, Int32Array, Int64Array, LargeBinaryArray, LargeStringArray, RecordBatch,
    StringArray, StringViewArray, Time32MillisecondArray, Time32SecondArray,
    Time64MicrosecondArray, Time64NanosecondArray, TimestampMicrosecondArray,
    TimestampMillisecondArray, TimestampNanosecondArray, TimestampSecondArray, UInt8Array,
    UInt16Array, UInt32Array, UInt64Array,
};
use duckdb::arrow::datatypes::{
    DataType as ArrowDataType, Field as ArrowField, SchemaRef as ArrowSchemaRef,
    TimeUnit as ArrowTimeUnit,
};
use duckdb::arrow::util::display::array_value_to_string;
#[cfg(test)]
use duckdb::types::{TimeUnit, ValueRef as DuckValueRef};
use jiff::civil::{Date, DateTime, Time};
use jiff::{SignedDuration, ToSpan};
use rsql_driver::{
    BoolColumn, BytesColumn, ChunkCursor, ColumnBatch, ColumnChunk, ColumnData, ColumnInfo,
    DataType, DynamicBytesColumn, DynamicColumn, DynamicStrColumn, Error, FromSql, NullBuffer,
    QueryResult, Result, ResultSchema, Row, StrColumn, TypedQueryResult, ValueRef,
};
use std::fmt::Write as _;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tokio::sync::mpsc;

const EPOCH_DATE: Date = jiff::civil::date(1970, 1, 1);
const EPOCH_TIME: Time = jiff::civil::time(0, 0, 0, 0);
const EPOCH_DATETIME: DateTime = jiff::civil::datetime(1970, 1, 1, 0, 0, 0, 0);

/// Returns the first field in `schema` whose Arrow data type is unsupported, if any.
pub(crate) fn first_unsupported_arrow_field(
    schema: &ArrowSchemaRef,
) -> Option<(&str, &ArrowDataType)> {
    schema.fields().iter().find_map(|field| {
        (!is_arrow_type_supported(field.data_type()))
            .then(|| (field.name().as_str(), field.data_type()))
    })
}

/// Returns `true` if every field in `schema` is supported by the zero-copy Arrow streaming fast
/// path.
#[cfg(test)]
pub(crate) fn is_arrow_schema_supported(schema: &ArrowSchemaRef) -> bool {
    first_unsupported_arrow_field(schema).is_none()
}

fn is_uuid_field(field: &ArrowField) -> bool {
    matches!(field.data_type(), ArrowDataType::FixedSizeBinary(16))
        && field
            .metadata()
            .get("ARROW:extension:name")
            .is_some_and(|name| {
                name.eq_ignore_ascii_case("arrow.uuid") || name.eq_ignore_ascii_case("duckdb.uuid")
            })
}

const fn is_arrow_type_supported(data_type: &ArrowDataType) -> bool {
    matches!(
        data_type,
        ArrowDataType::Null
            | ArrowDataType::Boolean
            | ArrowDataType::Int8
            | ArrowDataType::Int16
            | ArrowDataType::Int32
            | ArrowDataType::Int64
            | ArrowDataType::UInt8
            | ArrowDataType::UInt16
            | ArrowDataType::UInt32
            | ArrowDataType::UInt64
            | ArrowDataType::Float32
            | ArrowDataType::Float64
            | ArrowDataType::Utf8
            | ArrowDataType::LargeUtf8
            | ArrowDataType::Utf8View
            | ArrowDataType::Binary
            | ArrowDataType::LargeBinary
            | ArrowDataType::BinaryView
            | ArrowDataType::FixedSizeBinary(_)
            | ArrowDataType::Date32
            | ArrowDataType::Date64
            | ArrowDataType::Time32(ArrowTimeUnit::Second | ArrowTimeUnit::Millisecond)
            | ArrowDataType::Time64(ArrowTimeUnit::Microsecond | ArrowTimeUnit::Nanosecond)
            | ArrowDataType::Timestamp(_, _)
            | ArrowDataType::Decimal128(_, _)
            | ArrowDataType::Decimal256(_, _)
            | ArrowDataType::List(_)
            | ArrowDataType::LargeList(_)
            | ArrowDataType::FixedSizeList(_, _)
            | ArrowDataType::Struct(_)
            | ArrowDataType::Map(_, _)
            | ArrowDataType::Interval(_)
            | ArrowDataType::Duration(_)
            | ArrowDataType::Dictionary(_, _)
            | ArrowDataType::Union(_, _)
    )
}

const fn arrow_to_rsql_data_type(data_type: &ArrowDataType) -> DataType {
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
        ArrowDataType::Utf8
        | ArrowDataType::LargeUtf8
        | ArrowDataType::Utf8View
        | ArrowDataType::Decimal128(_, _)
        | ArrowDataType::Decimal256(_, _)
        | ArrowDataType::List(_)
        | ArrowDataType::LargeList(_)
        | ArrowDataType::FixedSizeList(_, _)
        | ArrowDataType::Struct(_)
        | ArrowDataType::Map(_, _)
        | ArrowDataType::Interval(_)
        | ArrowDataType::Duration(_)
        | ArrowDataType::Dictionary(_, _)
        | ArrowDataType::Union(_, _) => DataType::Str,
        ArrowDataType::Binary
        | ArrowDataType::LargeBinary
        | ArrowDataType::BinaryView
        | ArrowDataType::FixedSizeBinary(_) => DataType::Bytes,
        ArrowDataType::Date32 | ArrowDataType::Date64 => DataType::Date,
        ArrowDataType::Time32(_) | ArrowDataType::Time64(_) => DataType::Time,
        ArrowDataType::Timestamp(_, _) => DataType::DateTime,
        _ => DataType::Unknown,
    }
}

pub(crate) fn build_arrow_result_schema(schema: &ArrowSchemaRef) -> Arc<ResultSchema> {
    let columns: Vec<ColumnInfo> = schema
        .fields()
        .iter()
        .map(|field| {
            let data_type = if is_uuid_field(field) {
                DataType::Str
            } else {
                arrow_to_rsql_data_type(field.data_type())
            };
            ColumnInfo::with_type(
                field.name().as_str(),
                data_type,
                field.data_type().to_string(),
                Some(field.is_nullable()),
            )
        })
        .collect();
    ResultSchema::new(columns)
}

#[derive(Debug)]
struct ArrowStrViewCol(StringViewArray);

impl DynamicStrColumn for ArrowStrViewCol {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn get(&self, index: usize) -> Option<&str> {
        (index < self.0.len() && !self.0.is_null(index)).then(|| self.0.value(index))
    }
}

#[derive(Debug)]
struct ArrowBinViewCol(BinaryViewArray);

impl DynamicBytesColumn for ArrowBinViewCol {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn get(&self, index: usize) -> Option<&[u8]> {
        (index < self.0.len() && !self.0.is_null(index)).then(|| self.0.value(index))
    }
}

#[derive(Debug)]
struct ArrowFixedBinCol(FixedSizeBinaryArray);

impl DynamicBytesColumn for ArrowFixedBinCol {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn get(&self, index: usize) -> Option<&[u8]> {
        (index < self.0.len() && !self.0.is_null(index)).then(|| self.0.value(index))
    }
}

#[derive(Debug)]
struct FormattedStringsCol(Vec<Option<String>>);

impl DynamicStrColumn for FormattedStringsCol {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn get(&self, index: usize) -> Option<&str> {
        self.0.get(index).and_then(Option::as_deref)
    }
}

#[derive(Debug)]
enum DuckArrowColumn {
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
    Utf8View(ArrowStrViewCol),
    Binary(BinaryArray),
    LargeBinary(LargeBinaryArray),
    BinaryView(ArrowBinViewCol),
    FixedBinary(ArrowFixedBinCol),
    Date32(Date32Array),
    Date64(Date64Array),
    Time32Sec(Time32SecondArray),
    Time32Ms(Time32MillisecondArray),
    Time64Us(Time64MicrosecondArray),
    Time64Ns(Time64NanosecondArray),
    TsSec(TimestampSecondArray, bool),
    TsMs(TimestampMillisecondArray, bool),
    TsUs(TimestampMicrosecondArray, bool),
    TsNs(TimestampNanosecondArray, bool),
    DecimalStrings(FormattedStringsCol),
}

fn downcast_clone<T: Array + Clone + 'static>(column: &ArrayRef) -> Result<T> {
    let type_name = std::any::type_name::<T>();
    column
        .as_any()
        .downcast_ref::<T>()
        .cloned()
        .ok_or_else(|| Error::io(format!("Failed to downcast {type_name} array")))
}

impl DuckArrowColumn {
    fn from_field_and_array(field: Option<&ArrowField>, column: &ArrayRef) -> Result<Self> {
        if let Some(field) = field
            && is_uuid_field(field)
        {
            let arr: FixedSizeBinaryArray = downcast_clone(column)?;
            let mut formatted = Vec::with_capacity(arr.len());
            for idx in 0..arr.len() {
                if arr.is_null(idx) {
                    formatted.push(None);
                } else {
                    let bytes = arr.value(idx);
                    if bytes.len() == 16 {
                        let mut out = String::with_capacity(36);
                        for (i, byte) in bytes.iter().enumerate() {
                            if matches!(i, 4 | 6 | 8 | 10) {
                                out.push('-');
                            }
                            write!(&mut out, "{byte:02x}").unwrap_or_default();
                        }
                        formatted.push(Some(out));
                    } else {
                        formatted.push(None);
                    }
                }
            }
            return Ok(Self::DecimalStrings(FormattedStringsCol(formatted)));
        }
        Self::from_array(column)
    }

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
            ArrowDataType::Utf8View => Ok(Self::Utf8View(ArrowStrViewCol(downcast_clone(column)?))),
            ArrowDataType::Binary => Ok(Self::Binary(downcast_clone(column)?)),
            ArrowDataType::LargeBinary => Ok(Self::LargeBinary(downcast_clone(column)?)),
            ArrowDataType::BinaryView => {
                Ok(Self::BinaryView(ArrowBinViewCol(downcast_clone(column)?)))
            }
            ArrowDataType::FixedSizeBinary(_) => {
                Ok(Self::FixedBinary(ArrowFixedBinCol(downcast_clone(column)?)))
            }
            ArrowDataType::Date32 => Ok(Self::Date32(downcast_clone(column)?)),
            ArrowDataType::Date64 => Ok(Self::Date64(downcast_clone(column)?)),
            ArrowDataType::Time32(ArrowTimeUnit::Second) => {
                Ok(Self::Time32Sec(downcast_clone(column)?))
            }
            ArrowDataType::Time32(ArrowTimeUnit::Millisecond) => {
                Ok(Self::Time32Ms(downcast_clone(column)?))
            }
            ArrowDataType::Time64(ArrowTimeUnit::Microsecond) => {
                Ok(Self::Time64Us(downcast_clone(column)?))
            }
            ArrowDataType::Time64(ArrowTimeUnit::Nanosecond) => {
                Ok(Self::Time64Ns(downcast_clone(column)?))
            }
            ArrowDataType::Timestamp(ArrowTimeUnit::Second, tz) => {
                Ok(Self::TsSec(downcast_clone(column)?, tz.is_some()))
            }
            ArrowDataType::Timestamp(ArrowTimeUnit::Millisecond, tz) => {
                Ok(Self::TsMs(downcast_clone(column)?, tz.is_some()))
            }
            ArrowDataType::Timestamp(ArrowTimeUnit::Microsecond, tz) => {
                Ok(Self::TsUs(downcast_clone(column)?, tz.is_some()))
            }
            ArrowDataType::Timestamp(ArrowTimeUnit::Nanosecond, tz) => {
                Ok(Self::TsNs(downcast_clone(column)?, tz.is_some()))
            }
            ArrowDataType::Decimal128(_, _) => {
                let arr: Decimal128Array = downcast_clone(column)?;
                let mut formatted = Vec::with_capacity(arr.len());
                for idx in 0..arr.len() {
                    if arr.is_null(idx) {
                        formatted.push(None);
                    } else {
                        formatted.push(Some(arr.value_as_string(idx)));
                    }
                }
                Ok(Self::DecimalStrings(FormattedStringsCol(formatted)))
            }
            ArrowDataType::Decimal256(_, _) => {
                let arr: Decimal256Array = downcast_clone(column)?;
                let mut formatted = Vec::with_capacity(arr.len());
                for idx in 0..arr.len() {
                    if arr.is_null(idx) {
                        formatted.push(None);
                    } else {
                        formatted.push(Some(arr.value_as_string(idx)));
                    }
                }
                Ok(Self::DecimalStrings(FormattedStringsCol(formatted)))
            }
            ArrowDataType::List(_)
            | ArrowDataType::LargeList(_)
            | ArrowDataType::FixedSizeList(_, _)
            | ArrowDataType::Struct(_)
            | ArrowDataType::Map(_, _)
            | ArrowDataType::Interval(_)
            | ArrowDataType::Duration(_)
            | ArrowDataType::Dictionary(_, _)
            | ArrowDataType::Union(_, _) => {
                let mut formatted = Vec::with_capacity(column.len());
                for idx in 0..column.len() {
                    if column.is_null(idx) {
                        formatted.push(None);
                    } else {
                        let rendered = array_value_to_string(column.as_ref(), idx)
                            .map_err(|err| Error::decode(err.to_string()))?;
                        formatted.push(Some(rendered));
                    }
                }
                Ok(Self::DecimalStrings(FormattedStringsCol(formatted)))
            }
            _ => Err(Error::io(format!("Unsupported Arrow type: {data_type:?}"))),
        }
    }

    fn project_nulls<A: Array>(arr: &A) -> Option<NullBuffer<'_>> {
        arr.nulls().map(|nulls| NullBuffer::Bitmap {
            bytes: nulls.buffer().as_slice(),
            offset: nulls.inner().offset(),
            len: nulls.len(),
        })
    }

    fn row_len(&self) -> usize {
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
            Self::Utf8View(col) => col.len(),
            Self::Binary(arr) => arr.len(),
            Self::LargeBinary(arr) => arr.len(),
            Self::BinaryView(col) => col.len(),
            Self::FixedBinary(col) => col.len(),
            Self::Date32(arr) => arr.len(),
            Self::Date64(arr) => arr.len(),
            Self::Time32Sec(arr) => arr.len(),
            Self::Time32Ms(arr) => arr.len(),
            Self::Time64Us(arr) => arr.len(),
            Self::Time64Ns(arr) => arr.len(),
            Self::TsSec(arr, _) => arr.len(),
            Self::TsMs(arr, _) => arr.len(),
            Self::TsUs(arr, _) => arr.len(),
            Self::TsNs(arr, _) => arr.len(),
            Self::DecimalStrings(col) => col.len(),
        }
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
            Self::Utf8View(col) => ColumnData::Str(StrColumn::Dynamic(col)),
            Self::DecimalStrings(col) => ColumnData::Str(StrColumn::Dynamic(col)),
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
            Self::BinaryView(col) => ColumnData::Bytes(BytesColumn::Dynamic(col)),
            Self::FixedBinary(col) => ColumnData::Bytes(BytesColumn::Dynamic(col)),
            Self::Date32(_)
            | Self::Date64(_)
            | Self::Time32Sec(_)
            | Self::Time32Ms(_)
            | Self::Time64Us(_)
            | Self::Time64Ns(_)
            | Self::TsSec(_, _)
            | Self::TsMs(_, _)
            | Self::TsUs(_, _)
            | Self::TsNs(_, _) => ColumnData::Dynamic(self),
        }
    }

    fn get_value_ref(&self, row_index: usize) -> Result<ValueRef<'_>> {
        if row_index >= self.row_len() {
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
            Self::Utf8View(col) => Ok(col.get(row_index).map_or(ValueRef::Null, ValueRef::Str)),
            Self::DecimalStrings(col) => {
                Ok(col.get(row_index).map_or(ValueRef::Null, ValueRef::Str))
            }
            Self::Binary(arr) => read_arr!(arr, Bytes),
            Self::LargeBinary(arr) => read_arr!(arr, Bytes),
            Self::BinaryView(col) => Ok(col.get(row_index).map_or(ValueRef::Null, ValueRef::Bytes)),
            Self::FixedBinary(col) => {
                Ok(col.get(row_index).map_or(ValueRef::Null, ValueRef::Bytes))
            }
            _ => self.get_temporal_ref(row_index),
        }
    }

    fn get_temporal_ref(&self, row_index: usize) -> Result<ValueRef<'_>> {
        match self {
            Self::Date32(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let date = EPOCH_DATE.checked_add(i64::from(arr.value(row_index)).days())?;
                Ok(ValueRef::Date(date))
            }
            Self::Date64(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let duration = SignedDuration::from_millis(arr.value(row_index));
                let dt = EPOCH_DATETIME.checked_add(duration)?;
                Ok(ValueRef::Date(dt.date()))
            }
            Self::Time32Sec(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let time = EPOCH_TIME
                    .checked_add(SignedDuration::from_secs(i64::from(arr.value(row_index))))?;
                Ok(ValueRef::Time(time))
            }
            Self::Time32Ms(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let time = EPOCH_TIME
                    .checked_add(SignedDuration::from_millis(i64::from(arr.value(row_index))))?;
                Ok(ValueRef::Time(time))
            }
            Self::Time64Us(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let time =
                    EPOCH_TIME.checked_add(SignedDuration::from_micros(arr.value(row_index)))?;
                Ok(ValueRef::Time(time))
            }
            Self::Time64Ns(arr) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let time =
                    EPOCH_TIME.checked_add(SignedDuration::from_nanos(arr.value(row_index)))?;
                Ok(ValueRef::Time(time))
            }
            _ => self.get_timestamp_ref(row_index),
        }
    }

    fn get_timestamp_ref(&self, row_index: usize) -> Result<ValueRef<'_>> {
        match self {
            Self::TsSec(arr, with_tz) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let v = arr.value(row_index);
                if *with_tz {
                    Ok(ValueRef::Timestamp(jiff::Timestamp::from_second(v)?))
                } else {
                    Ok(ValueRef::DateTime(
                        EPOCH_DATETIME.checked_add(SignedDuration::from_secs(v))?,
                    ))
                }
            }
            Self::TsMs(arr, with_tz) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let v = arr.value(row_index);
                if *with_tz {
                    Ok(ValueRef::Timestamp(jiff::Timestamp::from_millisecond(v)?))
                } else {
                    Ok(ValueRef::DateTime(
                        EPOCH_DATETIME.checked_add(SignedDuration::from_millis(v))?,
                    ))
                }
            }
            Self::TsUs(arr, with_tz) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let v = arr.value(row_index);
                if *with_tz {
                    Ok(ValueRef::Timestamp(jiff::Timestamp::from_microsecond(v)?))
                } else {
                    Ok(ValueRef::DateTime(
                        EPOCH_DATETIME.checked_add(SignedDuration::from_micros(v))?,
                    ))
                }
            }
            Self::TsNs(arr, with_tz) => {
                if arr.is_null(row_index) {
                    return Ok(ValueRef::Null);
                }
                let v = arr.value(row_index);
                if *with_tz {
                    Ok(ValueRef::Timestamp(jiff::Timestamp::from_nanosecond(
                        i128::from(v),
                    )?))
                } else {
                    Ok(ValueRef::DateTime(
                        EPOCH_DATETIME.checked_add(SignedDuration::from_nanos(v))?,
                    ))
                }
            }
            _ => Ok(ValueRef::Null),
        }
    }

    #[inline]
    fn check_bounds(&self, row_index: usize) -> Result<()> {
        if row_index >= self.row_len() {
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
            Self::Utf8View(col) => Ok(col.get(row_index)),
            Self::DecimalStrings(col) => Ok(col.get(row_index)),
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
            Self::BinaryView(col) => Ok(col.get(row_index)),
            Self::FixedBinary(col) => Ok(col.get(row_index)),
            _ => match self.get_value_ref(row_index)? {
                ValueRef::Null => Ok(None),
                value => <&[u8]>::from_value_ref(value).map(Some),
            },
        }
    }
}

impl DynamicColumn for DuckArrowColumn {
    fn len(&self) -> usize {
        self.row_len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.get_value_ref(index)
    }
}

/// Zero-copy columnar batch wrapping a streamed DuckDB Arrow `RecordBatch`.
#[derive(Debug)]
pub(crate) struct DuckDbArrowBatch {
    schema: Arc<ResultSchema>,
    num_rows: usize,
    columns: Vec<DuckArrowColumn>,
}

impl DuckDbArrowBatch {
    pub(crate) fn from_record_batch(
        schema: Arc<ResultSchema>,
        batch: &RecordBatch,
    ) -> Result<Self> {
        let arrow_schema = batch.schema();
        let mut columns = Vec::with_capacity(batch.num_columns());
        for (idx, col) in batch.columns().iter().enumerate() {
            let field = arrow_schema.fields().get(idx).map(Arc::as_ref);
            columns.push(DuckArrowColumn::from_field_and_array(field, col)?);
        }
        Ok(Self {
            schema,
            num_rows: batch.num_rows(),
            columns,
        })
    }
}

impl ColumnBatch for DuckDbArrowBatch {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn num_rows(&self) -> usize {
        self.num_rows
    }

    fn column(&self, index: usize) -> Result<ColumnData<'_>> {
        let col = self
            .columns
            .get(index)
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))?;
        Ok(col.as_column_data())
    }
}

#[derive(Debug)]
struct DuckDbArrowCursor {
    batch: DuckDbArrowBatch,
    row_index: usize,
}

impl DuckDbArrowCursor {
    const fn new(batch: DuckDbArrowBatch) -> Self {
        Self {
            batch,
            row_index: 0,
        }
    }

    #[inline]
    fn col(&self, index: usize) -> Result<&DuckArrowColumn> {
        self.batch
            .columns
            .get(index)
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))
    }
}

impl Row for DuckDbArrowCursor {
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
        self.col(index)?.get_value_ref(self.row_index)
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        self.col(index)?.get_bool_at(self.row_index)
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        self.col(index)?.get_i32_at(self.row_index)
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        self.col(index)?.get_i64_at(self.row_index)
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        self.col(index)?.get_f32_at(self.row_index)
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        self.col(index)?.get_f64_at(self.row_index)
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        self.col(index)?.get_str_at(self.row_index)
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        self.col(index)?.get_bytes_at(self.row_index)
    }
}

#[derive(Debug)]
enum DuckDbRowInner {
    Arrow(DuckDbArrowCursor),
    Chunk(ChunkCursor),
}

/// Concrete zero-copy row view for [`DuckDbQueryResult`].
#[derive(Debug)]
pub struct DuckDbRow(DuckDbRowInner);

impl Row for DuckDbRow {
    #[inline]
    fn schema(&self) -> &ResultSchema {
        match &self.0 {
            DuckDbRowInner::Arrow(c) => c.schema(),
            DuckDbRowInner::Chunk(c) => c.schema(),
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match &self.0 {
            DuckDbRowInner::Arrow(c) => c.len(),
            DuckDbRowInner::Chunk(c) => c.len(),
        }
    }

    #[inline]
    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        match &self.0 {
            DuckDbRowInner::Arrow(c) => c.get_ref(index),
            DuckDbRowInner::Chunk(c) => c.get_ref(index),
        }
    }

    #[inline]
    fn is_null(&self, index: usize) -> Result<bool> {
        match &self.0 {
            DuckDbRowInner::Arrow(c) => c.is_null(index),
            DuckDbRowInner::Chunk(c) => c.is_null(index),
        }
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        match &self.0 {
            DuckDbRowInner::Arrow(c) => c.get_bool(index),
            DuckDbRowInner::Chunk(c) => c.get_bool(index),
        }
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        match &self.0 {
            DuckDbRowInner::Arrow(c) => c.get_i32(index),
            DuckDbRowInner::Chunk(c) => c.get_i32(index),
        }
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        match &self.0 {
            DuckDbRowInner::Arrow(c) => c.get_i64(index),
            DuckDbRowInner::Chunk(c) => c.get_i64(index),
        }
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        match &self.0 {
            DuckDbRowInner::Arrow(c) => c.get_f32(index),
            DuckDbRowInner::Chunk(c) => c.get_f32(index),
        }
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        match &self.0 {
            DuckDbRowInner::Arrow(c) => c.get_f64(index),
            DuckDbRowInner::Chunk(c) => c.get_f64(index),
        }
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        match &self.0 {
            DuckDbRowInner::Arrow(c) => c.get_str(index),
            DuckDbRowInner::Chunk(c) => c.get_str(index),
        }
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        match &self.0 {
            DuckDbRowInner::Arrow(c) => c.get_bytes(index),
            DuckDbRowInner::Chunk(c) => c.get_bytes(index),
        }
    }
}

#[derive(Debug)]
enum DuckDbSource {
    Chunk {
        initial: Option<ColumnChunk>,
        rx: Option<mpsc::Receiver<Result<ColumnChunk>>>,
    },
    Arrow {
        initial: Option<DuckDbArrowBatch>,
        rx: Option<mpsc::Receiver<Result<DuckDbArrowBatch>>>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DuckDbCursorState {
    Unstarted,
    Row,
    Batch,
}

/// Streaming query result for the `DuckDB` driver backed by true C++ Arrow streaming
/// (`stream_arrow`) for standard queries and packed [`ColumnChunk`]s for utility/exotic queries.
#[derive(Debug)]
pub struct DuckDbQueryResult<'c> {
    schema: Arc<ResultSchema>,
    source: DuckDbSource,
    active: Option<DuckDbRow>,
    state: DuckDbCursorState,
    _borrow: PhantomData<&'c mut crate::driver::Connection>,
}

impl DuckDbQueryResult<'_> {
    pub(crate) fn single(chunk: ColumnChunk) -> Self {
        let schema = Arc::clone(chunk.schema());
        Self {
            schema,
            source: DuckDbSource::Chunk {
                initial: Some(chunk),
                rx: None,
            },
            active: None,
            state: DuckDbCursorState::Unstarted,
            _borrow: PhantomData,
        }
    }

    pub(crate) const fn streaming(
        schema: Arc<ResultSchema>,
        initial: ColumnChunk,
        rx: mpsc::Receiver<Result<ColumnChunk>>,
    ) -> Self {
        Self {
            schema,
            source: DuckDbSource::Chunk {
                initial: Some(initial),
                rx: Some(rx),
            },
            active: None,
            state: DuckDbCursorState::Unstarted,
            _borrow: PhantomData,
        }
    }

    pub(crate) const fn arrow_single(
        schema: Arc<ResultSchema>,
        batch: Option<DuckDbArrowBatch>,
    ) -> Self {
        Self {
            schema,
            source: DuckDbSource::Arrow {
                initial: batch,
                rx: None,
            },
            active: None,
            state: DuckDbCursorState::Unstarted,
            _borrow: PhantomData,
        }
    }

    pub(crate) const fn arrow_stream(
        schema: Arc<ResultSchema>,
        initial: DuckDbArrowBatch,
        rx: mpsc::Receiver<Result<DuckDbArrowBatch>>,
    ) -> Self {
        Self {
            schema,
            source: DuckDbSource::Arrow {
                initial: Some(initial),
                rx: Some(rx),
            },
            active: None,
            state: DuckDbCursorState::Unstarted,
            _borrow: PhantomData,
        }
    }

    fn poll_next_active(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<DuckDbRow>>> {
        match &mut self.source {
            DuckDbSource::Chunk { initial, rx } => {
                if let Some(chunk) = initial.take() {
                    return Poll::Ready(Ok(Some(DuckDbRow(DuckDbRowInner::Chunk(
                        ChunkCursor::new(chunk),
                    )))));
                }
                let Some(receiver) = rx.as_mut() else {
                    return Poll::Ready(Ok(None));
                };
                match receiver.poll_recv(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Some(Ok(chunk))) => Poll::Ready(Ok(Some(DuckDbRow(
                        DuckDbRowInner::Chunk(ChunkCursor::new(chunk)),
                    )))),
                    Poll::Ready(Some(Err(err))) => {
                        *rx = None;
                        Poll::Ready(Err(err))
                    }
                    Poll::Ready(None) => {
                        *rx = None;
                        Poll::Ready(Ok(None))
                    }
                }
            }
            DuckDbSource::Arrow { initial, rx } => {
                if let Some(batch) = initial.take() {
                    return Poll::Ready(Ok(Some(DuckDbRow(DuckDbRowInner::Arrow(
                        DuckDbArrowCursor::new(batch),
                    )))));
                }
                let Some(receiver) = rx.as_mut() else {
                    return Poll::Ready(Ok(None));
                };
                match receiver.poll_recv(cx) {
                    Poll::Pending => Poll::Pending,
                    Poll::Ready(Some(Ok(batch))) => Poll::Ready(Ok(Some(DuckDbRow(
                        DuckDbRowInner::Arrow(DuckDbArrowCursor::new(batch)),
                    )))),
                    Poll::Ready(Some(Err(err))) => {
                        *rx = None;
                        Poll::Ready(Err(err))
                    }
                    Poll::Ready(None) => {
                        *rx = None;
                        Poll::Ready(Ok(None))
                    }
                }
            }
        }
    }
}

impl QueryResult for DuckDbQueryResult<'_> {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        loop {
            if this.state == DuckDbCursorState::Row
                && let Some(active) = &mut this.active
            {
                let advanced = match &mut active.0 {
                    DuckDbRowInner::Arrow(cursor) => {
                        let next = cursor.row_index + 1;
                        if next < cursor.batch.num_rows {
                            cursor.row_index = next;
                            true
                        } else {
                            false
                        }
                    }
                    DuckDbRowInner::Chunk(cursor) => {
                        let next = cursor.row_index() + 1;
                        if next < cursor.chunk().row_count() {
                            cursor.set_row(next);
                            true
                        } else {
                            false
                        }
                    }
                };
                if advanced {
                    return Poll::Ready(Ok(true));
                }
            }
            this.active = None;
            this.state = DuckDbCursorState::Unstarted;

            match this.poll_next_active(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(None)) => return Poll::Ready(Ok(false)),
                Poll::Ready(Ok(Some(row))) => {
                    let num_rows = match &row.0 {
                        DuckDbRowInner::Arrow(c) => c.batch.num_rows,
                        DuckDbRowInner::Chunk(c) => c.chunk().row_count(),
                    };
                    if num_rows > 0 {
                        this.active = Some(row);
                        this.state = DuckDbCursorState::Row;
                        return Poll::Ready(Ok(true));
                    }
                }
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        if self.state != DuckDbCursorState::Row {
            return None;
        }
        self.active.as_ref().map(|row| row as &dyn Row)
    }

    fn poll_advance_batch(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if this.state == DuckDbCursorState::Row
            && let Some(active) = &this.active
        {
            let has_unread = match &active.0 {
                DuckDbRowInner::Arrow(c) => c.row_index + 1 < c.batch.num_rows,
                DuckDbRowInner::Chunk(c) => c.row_index() + 1 < c.chunk().row_count(),
            };
            if has_unread {
                return Poll::Ready(Err(Error::decode(
                    "cannot switch from row iteration to batch iteration mid-batch",
                )));
            }
        }
        this.active = None;
        this.state = DuckDbCursorState::Unstarted;

        loop {
            match this.poll_next_active(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(None)) => return Poll::Ready(Ok(false)),
                Poll::Ready(Ok(Some(row))) => {
                    let num_rows = match &row.0 {
                        DuckDbRowInner::Arrow(c) => c.batch.num_rows,
                        DuckDbRowInner::Chunk(c) => c.chunk().row_count(),
                    };
                    if num_rows > 0 {
                        this.active = Some(row);
                        this.state = DuckDbCursorState::Batch;
                        return Poll::Ready(Ok(true));
                    }
                }
            }
        }
    }

    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        if self.state != DuckDbCursorState::Batch {
            return None;
        }
        self.active.as_ref().map(|row| match &row.0 {
            DuckDbRowInner::Arrow(c) => &c.batch as &dyn ColumnBatch,
            DuckDbRowInner::Chunk(c) => c.chunk() as &dyn ColumnBatch,
        })
    }
}

impl TypedQueryResult for DuckDbQueryResult<'_> {
    type Row<'r>
        = DuckDbRow
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&DuckDbRow> {
        if self.state != DuckDbCursorState::Row {
            return None;
        }
        self.active.as_ref()
    }
}

/// Decodes a `duckdb::Row` directly into `chunk`'s packed column buffers without per-cell
/// `String` or `Vec<u8>` allocations (fallback path for utility/exotic queries).
#[cfg(test)]
pub(crate) fn push_duckdb_row(
    row: &duckdb::Row<'_>,
    schema: &ResultSchema,
    chunk: &mut ColumnChunk,
    scratch: &mut String,
) -> Result<()> {
    let col_count = schema.len();
    for col_idx in 0..col_count {
        let value_ref = row
            .get_ref(col_idx)
            .map_err(crate::driver::map_duckdb_error)?;
        let cell = match value_ref {
            DuckValueRef::Null => ValueRef::Null,
            DuckValueRef::Boolean(v) => ValueRef::Bool(v),
            DuckValueRef::TinyInt(v) => ValueRef::I8(v),
            DuckValueRef::SmallInt(v) => ValueRef::I16(v),
            DuckValueRef::Int(v) => ValueRef::I32(v),
            DuckValueRef::BigInt(v) => ValueRef::I64(v),
            DuckValueRef::HugeInt(v) => ValueRef::I128(v),
            DuckValueRef::UTinyInt(v) => ValueRef::U8(v),
            DuckValueRef::USmallInt(v) => ValueRef::U16(v),
            DuckValueRef::UInt(v) => ValueRef::U32(v),
            DuckValueRef::UBigInt(v) => ValueRef::U64(v),
            DuckValueRef::Float(v) => ValueRef::F32(v),
            DuckValueRef::Double(v) => ValueRef::F64(v),
            DuckValueRef::Decimal(v) => {
                scratch.clear();
                write!(scratch, "{v}").map_err(|error| Error::io(error.to_string()))?;
                ValueRef::Str(scratch.as_str())
            }
            DuckValueRef::Text(bytes) => {
                let text = std::str::from_utf8(bytes)?;
                ValueRef::Str(text)
            }
            DuckValueRef::Blob(bytes) => ValueRef::Bytes(bytes),
            DuckValueRef::Date32(days) => {
                let date = EPOCH_DATE.checked_add(i64::from(days).days())?;
                ValueRef::Date(date)
            }
            DuckValueRef::Time64(unit, value) => {
                let duration = time_unit_to_signed_duration(unit, value);
                let time = EPOCH_TIME.checked_add(duration)?;
                ValueRef::Time(time)
            }
            DuckValueRef::Timestamp(unit, value) => {
                let duration = time_unit_to_signed_duration(unit, value);
                let date_time = EPOCH_DATETIME.checked_add(duration)?;
                ValueRef::DateTime(date_time)
            }
            _ => {
                let col_name = schema
                    .column(col_idx)
                    .map_or_else(String::new, |c| c.name().to_string());
                let data_type = value_ref.data_type();
                return Err(Error::unsupported_column_type(
                    col_name,
                    data_type.to_string(),
                ));
            }
        };
        chunk.push_cell(col_idx, cell);
    }
    chunk.finish_row();
    Ok(())
}

#[cfg(test)]
const fn time_unit_to_signed_duration(unit: TimeUnit, value: i64) -> SignedDuration {
    match unit {
        TimeUnit::Second => SignedDuration::from_secs(value),
        TimeUnit::Millisecond => SignedDuration::from_millis(value),
        TimeUnit::Microsecond => SignedDuration::from_micros(value),
        TimeUnit::Nanosecond => SignedDuration::from_nanos(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckdb::arrow::array::{DurationSecondArray, NullArray};
    use duckdb::arrow::datatypes::{Field as ArrowField, Schema as ArrowSchema};
    use rsql_driver::{ErrorKind, QueryResultExt, RowExt};

    fn build_scalar_arrow_columns() -> Vec<(ArrowField, ArrayRef)> {
        vec![
            (
                ArrowField::new("c_null", ArrowDataType::Null, true),
                Arc::new(NullArray::new(2)),
            ),
            (
                ArrowField::new("c_bool", ArrowDataType::Boolean, true),
                Arc::new(BooleanArray::from(vec![Some(true), None])),
            ),
            (
                ArrowField::new("c_i8", ArrowDataType::Int8, true),
                Arc::new(Int8Array::from(vec![Some(1i8), None])),
            ),
            (
                ArrowField::new("c_i16", ArrowDataType::Int16, true),
                Arc::new(Int16Array::from(vec![Some(2i16), None])),
            ),
            (
                ArrowField::new("c_i32", ArrowDataType::Int32, true),
                Arc::new(Int32Array::from(vec![Some(3i32), None])),
            ),
            (
                ArrowField::new("c_i64", ArrowDataType::Int64, true),
                Arc::new(Int64Array::from(vec![Some(4i64), None])),
            ),
            (
                ArrowField::new("c_u8", ArrowDataType::UInt8, true),
                Arc::new(UInt8Array::from(vec![Some(5u8), None])),
            ),
            (
                ArrowField::new("c_u16", ArrowDataType::UInt16, true),
                Arc::new(UInt16Array::from(vec![Some(6u16), None])),
            ),
            (
                ArrowField::new("c_u32", ArrowDataType::UInt32, true),
                Arc::new(UInt32Array::from(vec![Some(7u32), None])),
            ),
            (
                ArrowField::new("c_u64", ArrowDataType::UInt64, true),
                Arc::new(UInt64Array::from(vec![Some(8u64), None])),
            ),
            (
                ArrowField::new("c_f32", ArrowDataType::Float32, true),
                Arc::new(Float32Array::from(vec![Some(1.5f32), None])),
            ),
            (
                ArrowField::new("c_f64", ArrowDataType::Float64, true),
                Arc::new(Float64Array::from(vec![Some(2.5f64), None])),
            ),
            (
                ArrowField::new("c_utf8", ArrowDataType::Utf8, true),
                Arc::new(StringArray::from(vec![Some("s1"), None])),
            ),
            (
                ArrowField::new("c_large_utf8", ArrowDataType::LargeUtf8, true),
                Arc::new(LargeStringArray::from(vec![Some("s2"), None])),
            ),
            (
                ArrowField::new("c_utf8_view", ArrowDataType::Utf8View, true),
                Arc::new(StringViewArray::from(vec![Some("s3"), None])),
            ),
            (
                ArrowField::new("c_bin", ArrowDataType::Binary, true),
                Arc::new(BinaryArray::from_opt_vec(vec![
                    Some(b"b1".as_slice()),
                    None,
                ])),
            ),
            (
                ArrowField::new("c_large_bin", ArrowDataType::LargeBinary, true),
                Arc::new(LargeBinaryArray::from_opt_vec(vec![
                    Some(b"b2".as_slice()),
                    None,
                ])),
            ),
            (
                ArrowField::new("c_bin_view", ArrowDataType::BinaryView, true),
                Arc::new(BinaryViewArray::from(vec![Some(b"b3".as_slice()), None])),
            ),
        ]
    }

    fn build_temporal_and_decimal_arrow_columns() -> Vec<(ArrowField, ArrayRef)> {
        let dec = Decimal128Array::from(vec![Some(12_345i128), None])
            .with_precision_and_scale(10, 2)
            .expect("decimal");
        vec![
            (
                ArrowField::new("c_date32", ArrowDataType::Date32, true),
                Arc::new(Date32Array::from(vec![Some(18_628i32), None])),
            ),
            (
                ArrowField::new("c_date64", ArrowDataType::Date64, true),
                Arc::new(Date64Array::from(vec![Some(1_609_459_200_000i64), None])),
            ),
            (
                ArrowField::new("c_t32s", ArrowDataType::Time32(ArrowTimeUnit::Second), true),
                Arc::new(Time32SecondArray::from(vec![Some(3_600i32), None])),
            ),
            (
                ArrowField::new(
                    "c_t32ms",
                    ArrowDataType::Time32(ArrowTimeUnit::Millisecond),
                    true,
                ),
                Arc::new(Time32MillisecondArray::from(vec![Some(3_600_000i32), None])),
            ),
            (
                ArrowField::new(
                    "c_t64us",
                    ArrowDataType::Time64(ArrowTimeUnit::Microsecond),
                    true,
                ),
                Arc::new(Time64MicrosecondArray::from(vec![
                    Some(3_600_000_000i64),
                    None,
                ])),
            ),
            (
                ArrowField::new(
                    "c_t64ns",
                    ArrowDataType::Time64(ArrowTimeUnit::Nanosecond),
                    true,
                ),
                Arc::new(Time64NanosecondArray::from(vec![
                    Some(3_600_000_000_000i64),
                    None,
                ])),
            ),
            (
                ArrowField::new(
                    "c_tss",
                    ArrowDataType::Timestamp(ArrowTimeUnit::Second, None),
                    true,
                ),
                Arc::new(TimestampSecondArray::from(vec![
                    Some(1_704_067_200i64),
                    None,
                ])),
            ),
            (
                ArrowField::new(
                    "c_tsms",
                    ArrowDataType::Timestamp(ArrowTimeUnit::Millisecond, None),
                    true,
                ),
                Arc::new(TimestampMillisecondArray::from(vec![
                    Some(1_704_067_200_000i64),
                    None,
                ])),
            ),
            (
                ArrowField::new(
                    "c_tsus",
                    ArrowDataType::Timestamp(ArrowTimeUnit::Microsecond, None),
                    true,
                ),
                Arc::new(TimestampMicrosecondArray::from(vec![
                    Some(1_704_067_200_000_000i64),
                    None,
                ])),
            ),
            (
                ArrowField::new(
                    "c_tsns",
                    ArrowDataType::Timestamp(ArrowTimeUnit::Nanosecond, None),
                    true,
                ),
                Arc::new(TimestampNanosecondArray::from(vec![
                    Some(1_704_067_200_000_000_000i64),
                    None,
                ])),
            ),
            (
                ArrowField::new("c_dec", ArrowDataType::Decimal128(10, 2), true),
                Arc::new(dec),
            ),
        ]
    }

    fn build_full_arrow_batch() -> (ArrowSchemaRef, RecordBatch) {
        let mut fields_and_arrays = build_scalar_arrow_columns();
        fields_and_arrays.extend(build_temporal_and_decimal_arrow_columns());
        let (fields, arrays): (Vec<_>, Vec<_>) = fields_and_arrays.into_iter().unzip();
        let schema = Arc::new(ArrowSchema::new(fields));
        let batch = RecordBatch::try_new(Arc::clone(&schema), arrays).expect("record batch");
        (schema, batch)
    }

    #[test]
    fn test_arrow_schema_support_and_type_mapping() {
        let (arrow_schema, _) = build_full_arrow_batch();
        assert!(is_arrow_schema_supported(&arrow_schema));
        let rsql_schema = build_arrow_result_schema(&arrow_schema);
        assert_eq!(rsql_schema.len(), 29);

        let unsupported = Arc::new(ArrowSchema::new(vec![ArrowField::new(
            "ree",
            ArrowDataType::RunEndEncoded(
                Arc::new(ArrowField::new("run_ends", ArrowDataType::Int32, false)),
                Arc::new(ArrowField::new("values", ArrowDataType::Int32, true)),
            ),
            true,
        )]));
        assert!(!is_arrow_schema_supported(&unsupported));
        assert_eq!(
            arrow_to_rsql_data_type(unsupported.field(0).data_type()),
            DataType::Unknown
        );

        let dur_arr: ArrayRef = Arc::new(DurationSecondArray::from(vec![Some(1), None]));
        let dur_col = DuckArrowColumn::from_array(&dur_arr).expect("duration supported");
        assert!(dur_col.get_str_at(0).expect("str").is_some());
        assert_eq!(dur_col.get_str_at(1).expect("null"), None);
        assert!(downcast_clone::<Int64Array>(&dur_arr).is_err());

        let null_col = DuckArrowColumn::Null(1);
        assert_eq!(
            null_col.get_temporal_ref(0).expect("fallback"),
            ValueRef::Null
        );
    }

    #[tokio::test]
    async fn test_duck_arrow_batch_all_29_columns_row_and_column_batch() -> Result<()> {
        let (arrow_schema, record_batch) = build_full_arrow_batch();
        let rsql_schema = build_arrow_result_schema(&arrow_schema);
        let batch = DuckDbArrowBatch::from_record_batch(Arc::clone(&rsql_schema), &record_batch)?;

        assert_eq!(batch.schema().len(), 29);
        assert_eq!(batch.num_rows(), 2);
        assert!(batch.column(999).is_err());

        for idx in 0..29 {
            let col_data = batch.column(idx)?;
            assert_eq!(col_data.len(), 2);
            let v0 = col_data.get_value_ref(0)?;
            if idx == 0 {
                assert_eq!(v0, ValueRef::Null);
            } else {
                assert!(!v0.is_null());
            }
            assert_eq!(col_data.get_value_ref(1)?, ValueRef::Null);
            assert!(col_data.get_value_ref(99).is_err());
        }

        // Row iteration over DuckDbQueryResult::arrow_single
        let mut row_res = DuckDbQueryResult::arrow_single(Arc::clone(&rsql_schema), Some(batch));
        assert!(row_res.current_row().is_none());
        assert!(row_res.current_batch().is_none());

        let r0 = row_res.next().await?.expect("row 0");
        assert_eq!(r0.len(), 29);
        assert_eq!(r0.schema().len(), 29);
        assert_eq!(r0.get_ref(0)?, ValueRef::Null);
        assert_eq!(r0.get_ref(1)?, ValueRef::Bool(true));
        assert_eq!(r0.get_ref(2)?, ValueRef::I8(1));
        assert_eq!(r0.get_ref(3)?, ValueRef::I16(2));
        assert_eq!(r0.get_ref(4)?, ValueRef::I32(3));
        assert_eq!(r0.get_ref(5)?, ValueRef::I64(4));
        assert_eq!(r0.get_ref(6)?, ValueRef::U8(5));
        assert_eq!(r0.get_ref(7)?, ValueRef::U16(6));
        assert_eq!(r0.get_ref(8)?, ValueRef::U32(7));
        assert_eq!(r0.get_ref(9)?, ValueRef::U64(8));
        assert_eq!(r0.get_ref(10)?, ValueRef::F32(1.5));
        assert_eq!(r0.get_ref(11)?, ValueRef::F64(2.5));
        assert_eq!(r0.get_ref(12)?, ValueRef::Str("s1"));
        assert_eq!(r0.get_ref(13)?, ValueRef::Str("s2"));
        assert_eq!(r0.get_ref(14)?, ValueRef::Str("s3"));
        assert_eq!(r0.get_ref(15)?, ValueRef::Bytes(b"b1"));
        assert_eq!(r0.get_ref(16)?, ValueRef::Bytes(b"b2"));
        assert_eq!(r0.get_ref(17)?, ValueRef::Bytes(b"b3"));
        assert_eq!(
            r0.get_ref(18)?,
            ValueRef::Date(jiff::civil::date(2021, 1, 1))
        );
        assert_eq!(
            r0.get_ref(19)?,
            ValueRef::Date(jiff::civil::date(2021, 1, 1))
        );
        assert_eq!(
            r0.get_ref(20)?,
            ValueRef::Time(jiff::civil::time(1, 0, 0, 0))
        );
        assert_eq!(
            r0.get_ref(21)?,
            ValueRef::Time(jiff::civil::time(1, 0, 0, 0))
        );
        assert_eq!(
            r0.get_ref(22)?,
            ValueRef::Time(jiff::civil::time(1, 0, 0, 0))
        );
        assert_eq!(
            r0.get_ref(23)?,
            ValueRef::Time(jiff::civil::time(1, 0, 0, 0))
        );
        let dt = jiff::civil::datetime(2024, 1, 1, 0, 0, 0, 0);
        assert_eq!(r0.get_ref(24)?, ValueRef::DateTime(dt));
        assert_eq!(r0.get_ref(25)?, ValueRef::DateTime(dt));
        assert_eq!(r0.get_ref(26)?, ValueRef::DateTime(dt));
        assert_eq!(r0.get_ref(27)?, ValueRef::DateTime(dt));
        assert_eq!(r0.get_ref(28)?, ValueRef::Str("123.45"));
        assert!(r0.get_ref(999).is_err());

        let r1 = row_res.next().await?.expect("row 1");
        for idx in 0..29 {
            assert_eq!(r1.get_ref(idx)?, ValueRef::Null);
        }
        assert!(row_res.next().await?.is_none());

        // Batch iteration over DuckDbQueryResult::arrow_single
        let batch2 = DuckDbArrowBatch::from_record_batch(Arc::clone(&rsql_schema), &record_batch)?;
        let mut batch_res = DuckDbQueryResult::arrow_single(Arc::clone(&rsql_schema), Some(batch2));
        let b = batch_res.next_batch().await?.expect("batch");
        assert_eq!(b.num_rows(), 2);
        assert!(batch_res.next_batch().await?.is_none());

        // Empty arrow_single
        let mut empty = DuckDbQueryResult::arrow_single(rsql_schema, None);
        assert!(empty.next().await?.is_none());
        assert!(empty.next_batch().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_duckdb_query_result_arrow_stream() {
        let arrow_schema = Arc::new(ArrowSchema::new(vec![ArrowField::new(
            "id",
            ArrowDataType::Int64,
            false,
        )]));
        let rsql_schema = build_arrow_result_schema(&arrow_schema);

        let rb1 = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![Arc::new(Int64Array::from(vec![1i64, 2]))],
        )
        .expect("rb1");
        let rb_empty = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![Arc::new(Int64Array::from(Vec::<i64>::new()))],
        )
        .expect("rb_empty");
        let rb2 = RecordBatch::try_new(
            Arc::clone(&arrow_schema),
            vec![Arc::new(Int64Array::from(vec![3i64]))],
        )
        .expect("rb2");

        // Arrow stream with empty batch skipped + batch iteration
        let (tx, rx) = mpsc::channel(4);
        let b1 = DuckDbArrowBatch::from_record_batch(Arc::clone(&rsql_schema), &rb1).expect("b1");
        let b_empty = DuckDbArrowBatch::from_record_batch(Arc::clone(&rsql_schema), &rb_empty)
            .expect("b_empty");
        let b2 = DuckDbArrowBatch::from_record_batch(Arc::clone(&rsql_schema), &rb2).expect("b2");
        tx.send(Ok(b_empty)).await.expect("send empty");
        tx.send(Ok(b2)).await.expect("send b2");
        drop(tx);

        let mut stream_batch = DuckDbQueryResult::arrow_stream(Arc::clone(&rsql_schema), b1, rx);
        assert_eq!(stream_batch.schema().len(), 1);
        let mut total = 0usize;
        while let Some(batch) = stream_batch.next_batch().await.expect("batch") {
            total += batch.num_rows();
        }
        assert_eq!(total, 3);

        // Arrow stream error propagation on next() and next_batch()
        let (tx_err, rx_err) = mpsc::channel(2);
        let b_init =
            DuckDbArrowBatch::from_record_batch(Arc::clone(&rsql_schema), &rb1).expect("init");
        tx_err
            .send(Err(Error::io("stream err")))
            .await
            .expect("send err");
        drop(tx_err);
        let mut err_res = DuckDbQueryResult::arrow_stream(Arc::clone(&rsql_schema), b_init, rx_err);
        assert!(err_res.next().await.expect("r1").is_some());
        assert!(err_res.next().await.expect("r2").is_some());
        assert!(err_res.next().await.is_err());

        let (tx_err2, rx_err2) = mpsc::channel(2);
        let b_init2 =
            DuckDbArrowBatch::from_record_batch(Arc::clone(&rsql_schema), &rb1).expect("init2");
        tx_err2
            .send(Err(Error::io("batch err")))
            .await
            .expect("send err2");
        drop(tx_err2);
        let mut err_res2 =
            DuckDbQueryResult::arrow_stream(Arc::clone(&rsql_schema), b_init2, rx_err2);
        assert!(err_res2.next_batch().await.expect("b1").is_some());
        assert!(err_res2.next_batch().await.is_err());
    }

    #[tokio::test]
    async fn test_duckdb_query_result_single_and_channel() {
        let chunk_schema = ResultSchema::from_names(["id"]);
        let mut chunk = ColumnChunk::with_capacity(Arc::clone(&chunk_schema), 2);
        chunk.push_cell(0, ValueRef::I64(10));
        chunk.finish_row();
        let mut single_res = DuckDbQueryResult::single(chunk);
        assert_eq!(single_res.schema().len(), 1);
        assert!(single_res.current_row().is_none());
        assert!(single_res.current_batch().is_none());
        let row = single_res.next().await.expect("next").expect("single row");
        assert_eq!(row.get::<i64>(0).expect("id"), 10);
        assert!(single_res.next().await.expect("eof").is_none());

        let mut chunk_b = ColumnChunk::with_capacity(Arc::clone(&chunk_schema), 1);
        chunk_b.push_cell(0, ValueRef::I64(20));
        chunk_b.finish_row();
        let mut single_b = DuckDbQueryResult::single(chunk_b);
        let sb = single_b
            .next_batch()
            .await
            .expect("sb")
            .expect("single batch");
        assert_eq!(sb.num_rows(), 1);
        assert!(single_b.next_batch().await.expect("eof").is_none());

        // Streaming ColumnChunk path
        let (ctx, crx) = mpsc::channel(2);
        let mut c1 = ColumnChunk::with_capacity(Arc::clone(&chunk_schema), 1);
        c1.push_cell(0, ValueRef::I64(1));
        c1.finish_row();
        let mut c2 = ColumnChunk::with_capacity(Arc::clone(&chunk_schema), 1);
        c2.push_cell(0, ValueRef::I64(2));
        c2.finish_row();
        ctx.send(Ok(c2)).await.expect("send c2");
        drop(ctx);

        let mut chan_res = DuckDbQueryResult::streaming(Arc::clone(&chunk_schema), c1, crx);
        assert_eq!(chan_res.schema().len(), 1);
        assert!(chan_res.current_row().is_none());
        let mut ids = Vec::new();
        while let Some(r) = chan_res.next().await.expect("next") {
            ids.push(r.get::<i64>(0).expect("id"));
        }
        assert_eq!(ids, vec![1, 2]);

        let (chunk_tx, chunk_rx) = mpsc::channel(2);
        let mut c3 = ColumnChunk::with_capacity(Arc::clone(&chunk_schema), 1);
        c3.push_cell(0, ValueRef::I64(3));
        c3.finish_row();
        drop(chunk_tx);
        let mut chan_b = DuckDbQueryResult::streaming(chunk_schema, c3, chunk_rx);
        let cb = chan_b.next_batch().await.expect("cb").expect("chan batch");
        assert_eq!(cb.num_rows(), 1);
        assert!(chan_b.next_batch().await.expect("eof").is_none());
    }

    #[test]
    fn test_time_unit_to_signed_duration() {
        assert_eq!(
            time_unit_to_signed_duration(TimeUnit::Second, 5),
            SignedDuration::from_secs(5)
        );
        assert_eq!(
            time_unit_to_signed_duration(TimeUnit::Millisecond, 5),
            SignedDuration::from_millis(5)
        );
        assert_eq!(
            time_unit_to_signed_duration(TimeUnit::Microsecond, 5),
            SignedDuration::from_micros(5)
        );
        assert_eq!(
            time_unit_to_signed_duration(TimeUnit::Nanosecond, 5),
            SignedDuration::from_nanos(5)
        );
    }

    #[test]
    fn test_push_duckdb_row_all_types_and_unsupported() {
        let conn = duckdb::Connection::open_in_memory().expect("open");
        let sql = "SELECT \
            NULL AS c_null, \
            true AS c_bool, \
            CAST(1 AS TINYINT) AS c_i8, \
            CAST(2 AS SMALLINT) AS c_i16, \
            CAST(3 AS INTEGER) AS c_i32, \
            CAST(4 AS BIGINT) AS c_i64, \
            CAST(5 AS HUGEINT) AS c_i128, \
            CAST(6 AS UTINYINT) AS c_u8, \
            CAST(7 AS USMALLINT) AS c_u16, \
            CAST(8 AS UINTEGER) AS c_u32, \
            CAST(9 AS UBIGINT) AS c_u64, \
            CAST(1.5 AS FLOAT) AS c_f32, \
            CAST(2.5 AS DOUBLE) AS c_f64, \
            CAST(12.34 AS DECIMAL(10, 2)) AS c_dec, \
            'hello' AS c_txt, \
            CAST('bin' AS BLOB) AS c_blob, \
            DATE '2024-01-02' AS c_date, \
            TIME '12:34:56' AS c_time, \
            TIMESTAMP '2024-01-02 12:34:56' AS c_ts, \
            TIMESTAMP_S '2024-01-02 12:34:56' AS c_tss, \
            TIMESTAMP_MS '2024-01-02 12:34:56' AS c_tsms, \
            TIMESTAMP_NS '2024-01-02 12:34:56' AS c_tsns";

        let mut stmt = conn.prepare(sql).expect("prepare");
        let mut rows = stmt.query([]).expect("query");
        let col_names = rows.as_ref().expect("stmt").column_names();
        let schema = ResultSchema::from_names(col_names);
        let mut chunk = ColumnChunk::with_capacity(Arc::clone(&schema), 1);
        let mut scratch = String::new();
        let row = rows.next().expect("next").expect("row");
        push_duckdb_row(row, &schema, &mut chunk, &mut scratch).expect("push");
        assert_eq!(chunk.row_count(), 1);
        assert_eq!(
            chunk.column(0).expect("c0").get_value_ref(0).expect("v0"),
            ValueRef::Null
        );
        assert_eq!(
            chunk.column(1).expect("c1").get_value_ref(0).expect("v1"),
            ValueRef::Bool(true)
        );
        assert_eq!(
            chunk.column(6).expect("c6").get_value_ref(0).expect("v6"),
            ValueRef::I128(5)
        );
        assert_eq!(
            chunk
                .column(13)
                .expect("c13")
                .get_value_ref(0)
                .expect("v13"),
            ValueRef::Str("12.34")
        );
        assert_eq!(
            chunk
                .column(14)
                .expect("c14")
                .get_value_ref(0)
                .expect("v14"),
            ValueRef::Str("hello")
        );
        assert_eq!(
            chunk
                .column(15)
                .expect("c15")
                .get_value_ref(0)
                .expect("v15"),
            ValueRef::Bytes(b"bin")
        );
        assert_eq!(
            chunk
                .column(16)
                .expect("c16")
                .get_value_ref(0)
                .expect("v16"),
            ValueRef::Date(jiff::civil::date(2024, 1, 2))
        );
        assert_eq!(
            chunk
                .column(17)
                .expect("c17")
                .get_value_ref(0)
                .expect("v17"),
            ValueRef::Time(jiff::civil::time(12, 34, 56, 0))
        );

        // Unsupported LIST column returns UnsupportedColumnType
        let mut bad_stmt = conn.prepare("SELECT [1, 2] AS list_col").expect("bad prep");
        let mut bad_rows = bad_stmt.query([]).expect("bad query");
        let bad_schema = ResultSchema::from_names(["list_col"]);
        let mut bad_chunk = ColumnChunk::with_capacity(Arc::clone(&bad_schema), 1);
        let bad_row = bad_rows.next().expect("bad next").expect("bad row");
        let err = push_duckdb_row(bad_row, &bad_schema, &mut bad_chunk, &mut scratch);
        assert!(matches!(
            err.map_err(Error::into_kind),
            Err(ErrorKind::UnsupportedColumnType { .. })
        ));
    }

    #[tokio::test]
    async fn test_duckdb_row_typed_getters_arrow_and_chunk() -> Result<()> {
        let (arrow_schema, record_batch) = build_full_arrow_batch();
        let rsql_schema = build_arrow_result_schema(&arrow_schema);
        let batch = DuckDbArrowBatch::from_record_batch(Arc::clone(&rsql_schema), &record_batch)?;

        // Exercise direct DuckArrowColumn typed getters across all scalar variants and bounds
        for col in &batch.columns {
            assert!(col.get_bool_at(99).is_err());
        }
        assert_eq!(batch.columns[0].get_bool_at(0)?, None);
        assert_eq!(batch.columns[1].get_bool_at(0)?, Some(true));
        assert_eq!(batch.columns[1].get_bool_at(1)?, None);
        assert_eq!(batch.columns[2].get_bool_at(0)?, Some(true));
        for idx in [2, 3, 4, 6, 7] {
            assert!(batch.columns[idx].get_i32_at(0)?.is_some());
            assert_eq!(batch.columns[idx].get_i32_at(1)?, None);
        }
        assert_eq!(batch.columns[0].get_i32_at(0)?, None);
        assert_eq!(batch.columns[5].get_i32_at(0)?, Some(4));
        for idx in [2, 3, 4, 5, 6, 7, 8] {
            assert!(batch.columns[idx].get_i64_at(0)?.is_some());
            assert_eq!(batch.columns[idx].get_i64_at(1)?, None);
        }
        assert_eq!(batch.columns[0].get_i64_at(0)?, None);
        assert_eq!(batch.columns[9].get_i64_at(0)?, Some(8));
        assert_eq!(
            batch.columns[10].get_f32_at(0)?.map(f32::to_bits),
            Some(1.5f32.to_bits())
        );
        assert_eq!(batch.columns[0].get_f32_at(0)?, None);
        assert_eq!(
            batch.columns[2].get_f32_at(0)?.map(f32::to_bits),
            Some(1.0f32.to_bits())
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
            Some(1.0f64.to_bits())
        );
        assert_eq!(batch.columns[12].get_str_at(0)?, Some("s1"));
        assert_eq!(batch.columns[13].get_str_at(0)?, Some("s2"));
        assert_eq!(batch.columns[14].get_str_at(0)?, Some("s3"));
        assert_eq!(batch.columns[28].get_str_at(0)?, Some("123.45"));
        assert_eq!(batch.columns[0].get_str_at(0)?, None);
        assert!(batch.columns[1].get_str_at(0).is_err());
        assert_eq!(batch.columns[15].get_bytes_at(0)?, Some(b"b1".as_slice()));
        assert_eq!(batch.columns[16].get_bytes_at(0)?, Some(b"b2".as_slice()));
        assert_eq!(batch.columns[17].get_bytes_at(0)?, Some(b"b3".as_slice()));
        assert_eq!(batch.columns[0].get_bytes_at(0)?, None);
        assert!(batch.columns[1].get_bytes_at(0).is_err());

        verify_duckdb_arrow_row_wrapper(rsql_schema, batch).await?;
        verify_duckdb_chunk_row_wrapper().await
    }

    async fn verify_duckdb_arrow_row_wrapper(
        rsql_schema: Arc<ResultSchema>,
        batch: DuckDbArrowBatch,
    ) -> Result<()> {
        let mut arrow_res = DuckDbQueryResult::arrow_single(rsql_schema, Some(batch));
        assert!(arrow_res.current_typed_row().is_none());
        let r0 = arrow_res.next().await?.expect("row 0");
        assert!(r0.is_null(0)?);
        assert!(!r0.is_null(1)?);
        assert_eq!(r0.get_bool(1)?, Some(true));
        assert_eq!(r0.get_i32(4)?, Some(3));
        assert_eq!(r0.get_i64(5)?, Some(4));
        assert_eq!(r0.get_f32(10)?.map(f32::to_bits), Some(1.5f32.to_bits()));
        assert_eq!(r0.get_f64(11)?.map(f64::to_bits), Some(2.5f64.to_bits()));
        assert_eq!(r0.get_str(12)?, Some("s1"));
        assert_eq!(r0.get_bytes(15)?, Some(b"b1".as_slice()));
        assert!(arrow_res.current_typed_row().is_some());
        assert!(arrow_res.next_batch().await.is_err());
        Ok(())
    }

    async fn verify_duckdb_chunk_row_wrapper() -> Result<()> {
        let c_schema = ResultSchema::from_names(["b", "i32", "i64", "f32", "f64", "s", "bin"]);
        let mut chunk = ColumnChunk::with_capacity(c_schema, 2);
        for _ in 0..2 {
            chunk.push_cell(0, ValueRef::Bool(true));
            chunk.push_cell(1, ValueRef::I32(3));
            chunk.push_cell(2, ValueRef::I64(4));
            chunk.push_cell(3, ValueRef::F32(1.5));
            chunk.push_cell(4, ValueRef::F64(2.5));
            chunk.push_cell(5, ValueRef::Str("hi"));
            chunk.push_cell(6, ValueRef::Bytes(b"bin"));
            chunk.finish_row();
        }
        let mut chunk_res = DuckDbQueryResult::single(chunk);
        assert!(chunk_res.current_typed_row().is_none());
        let cr = chunk_res.next().await?.expect("chunk row 0");
        assert_eq!(cr.schema().len(), 7);
        assert_eq!(cr.len(), 7);
        assert_eq!(cr.get_ref(0)?, ValueRef::Bool(true));
        assert!(!cr.is_null(0)?);
        assert_eq!(cr.get_bool(0)?, Some(true));
        assert_eq!(cr.get_i32(1)?, Some(3));
        assert_eq!(cr.get_i64(2)?, Some(4));
        assert_eq!(cr.get_f32(3)?.map(f32::to_bits), Some(1.5f32.to_bits()));
        assert_eq!(cr.get_f64(4)?.map(f64::to_bits), Some(2.5f64.to_bits()));
        assert_eq!(cr.get_str(5)?, Some("hi"));
        assert_eq!(cr.get_bytes(6)?, Some(b"bin".as_slice()));
        assert!(chunk_res.next_batch().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn idle_stream_skips_empty_chunks_and_can_switch_after_last_row() {
        let schema = ResultSchema::from_names(vec!["id".to_string()]);
        let initial = ColumnChunk::with_capacity(Arc::clone(&schema), 1);
        let (tx, rx) = mpsc::channel(1);
        let mut result = DuckDbQueryResult::streaming(Arc::clone(&schema), initial, rx);
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(Pin::new(&mut result).poll_advance(&mut cx).is_pending());
        let mut next = ColumnChunk::with_capacity(schema, 1);
        next.push_cell(0, ValueRef::I64(42));
        next.finish_row();
        tx.send(Ok(next)).await.unwrap();
        drop(tx);
        assert!(result.next().await.unwrap().is_some());
        assert!(result.next_batch().await.unwrap().is_none());
    }
}
