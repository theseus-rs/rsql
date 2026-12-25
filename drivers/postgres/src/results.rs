use bit_vec::BitVec;
use futures_util::Stream;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use rsql_driver::Error::{IoError, UnsupportedColumnType};
use rsql_driver::{
    ArrayRef, ColumnInfo, DataType, QueryResult, Result, ResultSchema, Row, Value, ValueRef,
};
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::SystemTime;
use tokio_postgres::types::{FromSql, Type};
use tokio_postgres::{Column, Row as PgRow, RowStream};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PgColKind {
    Bit,
    BitArray,
    Bool,
    BoolArray,
    Int2,
    Int2Array,
    Int4,
    Int4Array,
    Int8,
    Int8Array,
    Float4,
    Float4Array,
    Float8,
    Float8Array,
    Text,
    InternalChar,
    TextArray,
    Numeric,
    NumericArray,
    Json,
    JsonArray,
    Bytea,
    ByteaArray,
    Date,
    DateArray,
    Time,
    TimeArray,
    Timestamp,
    TimestampArray,
    Timestamptz,
    TimestamptzArray,
    Oid,
    OidArray,
    Uuid,
    UuidArray,
    Void,
    Unsupported,
}

impl PgColKind {
    const fn needs_extra_buffer(self) -> bool {
        matches!(self, Self::Bit | Self::Json | Self::InternalChar)
    }
}

pub(crate) const fn classify_pg_type(column_type: &Type) -> (DataType, PgColKind) {
    match *column_type {
        Type::BIT | Type::VARBIT => (DataType::Str, PgColKind::Bit),
        Type::BIT_ARRAY | Type::VARBIT_ARRAY => (DataType::Array, PgColKind::BitArray),
        Type::BOOL => (DataType::Bool, PgColKind::Bool),
        Type::BOOL_ARRAY => (DataType::Array, PgColKind::BoolArray),
        Type::INT2 => (DataType::I16, PgColKind::Int2),
        Type::INT2_ARRAY => (DataType::Array, PgColKind::Int2Array),
        Type::INT4 => (DataType::I32, PgColKind::Int4),
        Type::INT4_ARRAY => (DataType::Array, PgColKind::Int4Array),
        Type::INT8 => (DataType::I64, PgColKind::Int8),
        Type::INT8_ARRAY => (DataType::Array, PgColKind::Int8Array),
        Type::FLOAT4 => (DataType::F32, PgColKind::Float4),
        Type::FLOAT4_ARRAY => (DataType::Array, PgColKind::Float4Array),
        Type::FLOAT8 => (DataType::F64, PgColKind::Float8),
        Type::FLOAT8_ARRAY => (DataType::Array, PgColKind::Float8Array),
        Type::TEXT | Type::VARCHAR | Type::BPCHAR | Type::NAME => (DataType::Str, PgColKind::Text),
        Type::CHAR => (DataType::Str, PgColKind::InternalChar),
        Type::TEXT_ARRAY
        | Type::VARCHAR_ARRAY
        | Type::CHAR_ARRAY
        | Type::BPCHAR_ARRAY
        | Type::NAME_ARRAY => (DataType::Array, PgColKind::TextArray),
        Type::NUMERIC => (DataType::Decimal, PgColKind::Numeric),
        Type::NUMERIC_ARRAY => (DataType::Array, PgColKind::NumericArray),
        Type::JSON | Type::JSONB => (DataType::Map, PgColKind::Json),
        Type::JSON_ARRAY | Type::JSONB_ARRAY => (DataType::Array, PgColKind::JsonArray),
        Type::BYTEA => (DataType::Bytes, PgColKind::Bytea),
        Type::BYTEA_ARRAY => (DataType::Array, PgColKind::ByteaArray),
        Type::DATE => (DataType::Date, PgColKind::Date),
        Type::DATE_ARRAY => (DataType::Array, PgColKind::DateArray),
        Type::TIME | Type::TIMETZ => (DataType::Time, PgColKind::Time),
        Type::TIME_ARRAY | Type::TIMETZ_ARRAY => (DataType::Array, PgColKind::TimeArray),
        Type::TIMESTAMP => (DataType::DateTime, PgColKind::Timestamp),
        Type::TIMESTAMP_ARRAY => (DataType::Array, PgColKind::TimestampArray),
        Type::TIMESTAMPTZ => (DataType::DateTime, PgColKind::Timestamptz),
        Type::TIMESTAMPTZ_ARRAY => (DataType::Array, PgColKind::TimestamptzArray),
        Type::OID => (DataType::U32, PgColKind::Oid),
        Type::OID_ARRAY => (DataType::Array, PgColKind::OidArray),
        Type::UUID => (DataType::Uuid, PgColKind::Uuid),
        Type::UUID_ARRAY => (DataType::Array, PgColKind::UuidArray),
        Type::VOID => (DataType::Null, PgColKind::Void),
        _ => (DataType::Unknown, PgColKind::Unsupported),
    }
}

pub(crate) fn build_schema_and_decoders(
    columns: &[Column],
) -> (Arc<ResultSchema>, Arc<[PgColKind]>, bool) {
    let mut infos = Vec::with_capacity(columns.len());
    let mut decoders = Vec::with_capacity(columns.len());
    let mut has_extras = false;

    for column in columns {
        let col_type = column.type_();
        let (data_type, kind) = classify_pg_type(col_type);
        if kind.needs_extra_buffer() {
            has_extras = true;
        }
        infos.push(ColumnInfo::with_type(
            column.name(),
            data_type,
            col_type.name(),
            None,
        ));
        decoders.push(kind);
    }

    (ResultSchema::new(infos), decoders.into(), has_extras)
}

#[derive(Debug)]
struct PgRowView {
    row: PgRow,
    schema: Arc<ResultSchema>,
    decoders: Arc<[PgColKind]>,
    extras: Vec<Option<Value>>,
}

impl PgRowView {
    fn new(
        row: PgRow,
        schema: Arc<ResultSchema>,
        decoders: Arc<[PgColKind]>,
        has_extras: bool,
    ) -> Result<Self> {
        let mut view = Self {
            row,
            schema,
            decoders,
            extras: Vec::new(),
        };
        if has_extras {
            view.populate_extras()?;
        }
        Ok(view)
    }

    fn replace_row(&mut self, row: PgRow, has_extras: bool) -> Result<()> {
        self.row = row;
        if has_extras {
            self.populate_extras()?;
        }
        Ok(())
    }

    fn populate_extras(&mut self) -> Result<()> {
        let len = self.decoders.len();
        if self.extras.len() != len {
            self.extras.resize_with(len, || None);
        }
        for (idx, kind) in self.decoders.iter().enumerate() {
            match kind {
                PgColKind::Bit => {
                    let val = decode_opt::<BitVec>(&self.row, idx)?
                        .map_or(Value::Null, |bits| Value::String(bit_string(&bits)));
                    if let Some(slot) = self.extras.get_mut(idx) {
                        *slot = Some(val);
                    }
                }
                PgColKind::Json => {
                    let val = decode_opt::<serde_json::Value>(&self.row, idx)?
                        .map_or(Value::Null, Value::from);
                    if let Some(slot) = self.extras.get_mut(idx) {
                        *slot = Some(val);
                    }
                }
                PgColKind::InternalChar => {
                    let val = decode_opt::<i8>(&self.row, idx)?.map_or(Value::Null, |byte| {
                        Value::String(char::from(byte.cast_unsigned()).to_string())
                    });
                    if let Some(slot) = self.extras.get_mut(idx) {
                        *slot = Some(val);
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Row for PgRowView {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn len(&self) -> usize {
        self.decoders.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let kind = *self.decoders.get(index).ok_or_else(|| {
            rsql_driver::Error::Decode(format!("column index {index} out of bounds"))
        })?;

        match kind {
            PgColKind::Bit | PgColKind::Json | PgColKind::InternalChar => Ok(self
                .extras
                .get(index)
                .and_then(Option::as_ref)
                .map_or(ValueRef::Null, Value::as_ref)),
            PgColKind::BitArray => {
                decode_array(&self.row, index, |v: BitVec| Value::String(bit_string(&v)))
            }
            PgColKind::Bool => {
                Ok(decode_opt::<bool>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Bool))
            }
            PgColKind::BoolArray => decode_array(&self.row, index, Value::Bool),
            PgColKind::Int2 => {
                Ok(decode_opt::<i16>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::I16))
            }
            PgColKind::Int2Array => decode_array(&self.row, index, Value::I16),
            PgColKind::Int4 => {
                Ok(decode_opt::<i32>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::I32))
            }
            PgColKind::Int4Array => decode_array(&self.row, index, Value::I32),
            PgColKind::Int8 => {
                Ok(decode_opt::<i64>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::I64))
            }
            PgColKind::Int8Array => decode_array(&self.row, index, Value::I64),
            PgColKind::Float4 => {
                Ok(decode_opt::<f32>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::F32))
            }
            PgColKind::Float4Array => decode_array(&self.row, index, Value::F32),
            PgColKind::Float8 => {
                Ok(decode_opt::<f64>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::F64))
            }
            PgColKind::Float8Array => decode_array(&self.row, index, Value::F64),
            PgColKind::Text => {
                Ok(decode_opt::<&str>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Str))
            }
            PgColKind::TextArray => decode_array(&self.row, index, Value::String),
            PgColKind::Numeric => Ok(decode_opt::<rust_decimal::Decimal>(&self.row, index)?
                .map_or(ValueRef::Null, ValueRef::Decimal)),
            PgColKind::NumericArray => decode_array(&self.row, index, Value::Decimal),
            PgColKind::JsonArray => {
                decode_array::<serde_json::Value>(&self.row, index, Value::from)
            }
            PgColKind::Bytea => {
                Ok(decode_opt::<&[u8]>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Bytes))
            }
            PgColKind::ByteaArray => decode_array(&self.row, index, Value::Bytes),
            PgColKind::Date => {
                Ok(decode_opt::<Date>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Date))
            }
            PgColKind::DateArray => decode_array(&self.row, index, Value::Date),
            PgColKind::Time => {
                Ok(decode_opt::<Time>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Time))
            }
            PgColKind::TimeArray => decode_array(&self.row, index, Value::Time),
            PgColKind::Timestamp => Ok(decode_opt::<DateTime>(&self.row, index)?
                .map_or(ValueRef::Null, ValueRef::DateTime)),
            PgColKind::TimestampArray => decode_array(&self.row, index, Value::DateTime),
            PgColKind::Timestamptz => match decode_opt::<SystemTime>(&self.row, index)? {
                Some(system_time) => Ok(ValueRef::DateTime(system_time_to_datetime(system_time)?)),
                None => Ok(ValueRef::Null),
            },
            PgColKind::TimestamptzArray => match decode_opt::<Vec<SystemTime>>(&self.row, index)? {
                Some(items) => {
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        out.push(Value::DateTime(system_time_to_datetime(item)?));
                    }
                    Ok(ValueRef::Array(ArrayRef::Owned(out.into_boxed_slice())))
                }
                None => Ok(ValueRef::Null),
            },
            PgColKind::Oid => {
                Ok(decode_opt::<u32>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::U32))
            }
            PgColKind::OidArray => decode_array(&self.row, index, Value::U32),
            PgColKind::Uuid => {
                Ok(decode_opt::<Uuid>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Uuid))
            }
            PgColKind::UuidArray => decode_array(&self.row, index, Value::Uuid),
            PgColKind::Void => Ok(ValueRef::Null),
            PgColKind::Unsupported => {
                let col = self.schema.column(index);
                Err(UnsupportedColumnType {
                    column_name: col.map_or_else(String::new, |c| c.name().to_string()),
                    column_type: col.map_or_else(String::new, |c| c.native_type().to_string()),
                })
            }
        }
    }
}

/// Streaming query result for the `tokio-postgres` driver holding at most one active `Row`.
pub struct PostgresQueryResult<'c> {
    schema: Arc<ResultSchema>,
    decoders: Arc<[PgColKind]>,
    has_extras: bool,
    stream: Option<Pin<Box<RowStream>>>,
    active: Option<PgRowView>,
    _borrow: PhantomData<&'c mut crate::driver::Connection>,
}

impl std::fmt::Debug for PostgresQueryResult<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgresQueryResult")
            .field("schema", &self.schema)
            .field("has_active", &self.active.is_some())
            .finish_non_exhaustive()
    }
}

impl PostgresQueryResult<'_> {
    pub(crate) fn new(
        schema: Arc<ResultSchema>,
        decoders: Arc<[PgColKind]>,
        has_extras: bool,
        stream: RowStream,
    ) -> Self {
        Self {
            schema,
            decoders,
            has_extras,
            stream: Some(Box::pin(stream)),
            active: None,
            _borrow: PhantomData,
        }
    }

    fn set_active_row(&mut self, row: PgRow) -> Result<()> {
        if let Some(view) = &mut self.active {
            view.replace_row(row, self.has_extras)
        } else {
            let view = PgRowView::new(
                row,
                Arc::clone(&self.schema),
                Arc::clone(&self.decoders),
                self.has_extras,
            )?;
            self.active = Some(view);
            Ok(())
        }
    }
}

impl QueryResult for PostgresQueryResult<'_> {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        let Some(stream) = &mut this.stream else {
            this.active = None;
            return Poll::Ready(Ok(false));
        };

        match stream.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(row))) => match this.set_active_row(row) {
                Ok(()) => Poll::Ready(Ok(true)),
                Err(err) => {
                    this.active = None;
                    this.stream = None;
                    Poll::Ready(Err(err))
                }
            },
            Poll::Ready(Some(Err(err))) => {
                this.active = None;
                this.stream = None;
                Poll::Ready(Err(crate::driver::map_pg_error(&err)))
            }
            Poll::Ready(None) => {
                this.active = None;
                this.stream = None;
                Poll::Ready(Ok(false))
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.active.as_ref().map(|view| view as &dyn Row)
    }
}

fn decode_opt<'r, T: FromSql<'r>>(row: &'r PgRow, column_index: usize) -> Result<Option<T>> {
    row.try_get::<_, Option<T>>(column_index)
        .map_err(|error| IoError(error.to_string()))
}

fn decode_array<'r, T: FromSql<'r>>(
    row: &'r PgRow,
    column_index: usize,
    to_value: impl Fn(T) -> Value,
) -> Result<ValueRef<'r>> {
    match decode_opt::<Vec<T>>(row, column_index)? {
        Some(value_array) => {
            let mut values = Vec::with_capacity(value_array.len());
            for value in value_array {
                values.push(to_value(value));
            }
            Ok(ValueRef::Array(ArrayRef::Owned(values.into_boxed_slice())))
        }
        None => Ok(ValueRef::Null),
    }
}

fn system_time_to_datetime(value: SystemTime) -> Result<DateTime> {
    let timestamp = jiff::Timestamp::try_from(value).map_err(|error| IoError(error.to_string()))?;
    Ok(timestamp.to_zoned_datetime(TimeZone::UTC).datetime())
}

fn bit_string(value: &BitVec) -> String {
    let mut out = String::with_capacity(value.len());
    for bit in value {
        out.push(if bit { '1' } else { '0' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_classify_pg_type_scalars() {
        let cases = [
            (Type::BIT, DataType::Str, PgColKind::Bit, true),
            (Type::VARBIT, DataType::Str, PgColKind::Bit, true),
            (Type::BOOL, DataType::Bool, PgColKind::Bool, false),
            (Type::INT2, DataType::I16, PgColKind::Int2, false),
            (Type::INT4, DataType::I32, PgColKind::Int4, false),
            (Type::INT8, DataType::I64, PgColKind::Int8, false),
            (Type::FLOAT4, DataType::F32, PgColKind::Float4, false),
            (Type::FLOAT8, DataType::F64, PgColKind::Float8, false),
            (Type::TEXT, DataType::Str, PgColKind::Text, false),
            (Type::VARCHAR, DataType::Str, PgColKind::Text, false),
            (Type::BPCHAR, DataType::Str, PgColKind::Text, false),
            (Type::NAME, DataType::Str, PgColKind::Text, false),
            (Type::CHAR, DataType::Str, PgColKind::InternalChar, true),
            (Type::NUMERIC, DataType::Decimal, PgColKind::Numeric, false),
            (Type::JSON, DataType::Map, PgColKind::Json, true),
            (Type::JSONB, DataType::Map, PgColKind::Json, true),
            (Type::BYTEA, DataType::Bytes, PgColKind::Bytea, false),
            (Type::DATE, DataType::Date, PgColKind::Date, false),
            (Type::TIME, DataType::Time, PgColKind::Time, false),
            (Type::TIMETZ, DataType::Time, PgColKind::Time, false),
            (
                Type::TIMESTAMP,
                DataType::DateTime,
                PgColKind::Timestamp,
                false,
            ),
            (
                Type::TIMESTAMPTZ,
                DataType::DateTime,
                PgColKind::Timestamptz,
                false,
            ),
            (Type::OID, DataType::U32, PgColKind::Oid, false),
            (Type::UUID, DataType::Uuid, PgColKind::Uuid, false),
            (Type::VOID, DataType::Null, PgColKind::Void, false),
            (Type::XML, DataType::Unknown, PgColKind::Unsupported, false),
        ];

        for (ty, expected_dt, expected_kind, expected_extra) in cases {
            let (dt, kind) = classify_pg_type(&ty);
            assert_eq!(dt, expected_dt, "type {ty}");
            assert_eq!(kind, expected_kind, "type {ty}");
            assert_eq!(kind.needs_extra_buffer(), expected_extra);
        }
    }

    #[test]
    fn test_classify_pg_type_arrays() {
        let cases = [
            (Type::BIT_ARRAY, PgColKind::BitArray),
            (Type::VARBIT_ARRAY, PgColKind::BitArray),
            (Type::BOOL_ARRAY, PgColKind::BoolArray),
            (Type::INT2_ARRAY, PgColKind::Int2Array),
            (Type::INT4_ARRAY, PgColKind::Int4Array),
            (Type::INT8_ARRAY, PgColKind::Int8Array),
            (Type::FLOAT4_ARRAY, PgColKind::Float4Array),
            (Type::FLOAT8_ARRAY, PgColKind::Float8Array),
            (Type::TEXT_ARRAY, PgColKind::TextArray),
            (Type::VARCHAR_ARRAY, PgColKind::TextArray),
            (Type::CHAR_ARRAY, PgColKind::TextArray),
            (Type::BPCHAR_ARRAY, PgColKind::TextArray),
            (Type::NAME_ARRAY, PgColKind::TextArray),
            (Type::NUMERIC_ARRAY, PgColKind::NumericArray),
            (Type::JSON_ARRAY, PgColKind::JsonArray),
            (Type::JSONB_ARRAY, PgColKind::JsonArray),
            (Type::BYTEA_ARRAY, PgColKind::ByteaArray),
            (Type::DATE_ARRAY, PgColKind::DateArray),
            (Type::TIME_ARRAY, PgColKind::TimeArray),
            (Type::TIMETZ_ARRAY, PgColKind::TimeArray),
            (Type::TIMESTAMP_ARRAY, PgColKind::TimestampArray),
            (Type::TIMESTAMPTZ_ARRAY, PgColKind::TimestamptzArray),
            (Type::OID_ARRAY, PgColKind::OidArray),
            (Type::UUID_ARRAY, PgColKind::UuidArray),
        ];

        for (ty, expected_kind) in cases {
            let (dt, kind) = classify_pg_type(&ty);
            assert_eq!(dt, DataType::Array, "type {ty}");
            assert_eq!(kind, expected_kind, "type {ty}");
            assert!(!kind.needs_extra_buffer());
        }
    }

    #[test]
    fn test_bit_string_and_system_time() -> Result<()> {
        let mut bits = BitVec::new();
        bits.push(true);
        bits.push(false);
        bits.push(true);
        assert_eq!(bit_string(&bits), "101");

        let dt = system_time_to_datetime(SystemTime::UNIX_EPOCH)?;
        assert_eq!(dt, DateTime::constant(1970, 1, 1, 0, 0, 0, 0));
        Ok(())
    }
}
