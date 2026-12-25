use bit_vec::BitVec;
use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use futures_util::Stream;
use jiff::civil::{Date, DateTime, Time};
use rsql_driver::Error::{IoError, UnsupportedColumnType};
use rsql_driver::{
    ArrayRef, ColumnInfo, DataType, QueryResult, Result, ResultSchema, Row, Value, ValueRef,
};
use sqlx::postgres::types::Oid;
use sqlx::postgres::{PgColumn, PgRow};
use sqlx::{Column, Decode, Row as SqlxRow, Type, TypeInfo, ValueRef as SqlxValueRef};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use uuid::Uuid;

pub(crate) type PgRowStream<'c> =
    Pin<Box<dyn Stream<Item = core::result::Result<PgRow, sqlx::Error>> + Send + 'c>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PgColKind {
    Bool,
    BoolArray,
    Text,
    InternalChar,
    TextArray,
    Bytea,
    ByteaArray,
    Int2,
    Int2Array,
    Int4,
    Int4Array,
    Int8,
    Int8Array,
    Oid,
    OidArray,
    Float4,
    Float4Array,
    Float8,
    Float8Array,
    Numeric,
    NumericArray,
    Json,
    JsonArray,
    Date,
    DateArray,
    Time,
    TimeArray,
    Timestamp,
    TimestampArray,
    Timestamptz,
    TimestamptzArray,
    Bit,
    BitArray,
    Uuid,
    UuidArray,
    Void,
    Unsupported,
}

impl PgColKind {
    const fn needs_extra_buffer(self) -> bool {
        matches!(self, Self::Bit | Self::Json)
    }
}

pub(crate) fn classify_pg_type(type_name: &str) -> (DataType, PgColKind) {
    match type_name {
        "BOOL" => (DataType::Bool, PgColKind::Bool),
        "BOOL[]" => (DataType::Array, PgColKind::BoolArray),
        "CHAR" | "BPCHAR" | "NAME" | "TEXT" | "VARCHAR" => (DataType::Str, PgColKind::Text),
        "\"CHAR\"" => (DataType::Str, PgColKind::InternalChar),
        "CHAR[]" | "BPCHAR[]" | "\"CHAR\"[]" | "NAME[]" | "TEXT[]" | "VARCHAR[]" => {
            (DataType::Array, PgColKind::TextArray)
        }
        "BYTEA" => (DataType::Bytes, PgColKind::Bytea),
        "BYTEA[]" => (DataType::Array, PgColKind::ByteaArray),
        "INT2" => (DataType::I16, PgColKind::Int2),
        "INT2[]" => (DataType::Array, PgColKind::Int2Array),
        "INT4" => (DataType::I32, PgColKind::Int4),
        "INT4[]" => (DataType::Array, PgColKind::Int4Array),
        "INT8" => (DataType::I64, PgColKind::Int8),
        "INT8[]" => (DataType::Array, PgColKind::Int8Array),
        "OID" => (DataType::U32, PgColKind::Oid),
        "OID[]" => (DataType::Array, PgColKind::OidArray),
        "FLOAT4" => (DataType::F32, PgColKind::Float4),
        "FLOAT4[]" => (DataType::Array, PgColKind::Float4Array),
        "FLOAT8" => (DataType::F64, PgColKind::Float8),
        "FLOAT8[]" => (DataType::Array, PgColKind::Float8Array),
        "NUMERIC" => (DataType::Decimal, PgColKind::Numeric),
        "NUMERIC[]" => (DataType::Array, PgColKind::NumericArray),
        "JSON" | "JSONB" => (DataType::Map, PgColKind::Json),
        "JSON[]" | "JSONB[]" => (DataType::Array, PgColKind::JsonArray),
        "DATE" => (DataType::Date, PgColKind::Date),
        "DATE[]" => (DataType::Array, PgColKind::DateArray),
        "TIME" | "TIMETZ" => (DataType::Time, PgColKind::Time),
        "TIME[]" | "TIMETZ[]" => (DataType::Array, PgColKind::TimeArray),
        "TIMESTAMP" => (DataType::DateTime, PgColKind::Timestamp),
        "TIMESTAMP[]" => (DataType::Array, PgColKind::TimestampArray),
        "TIMESTAMPTZ" => (DataType::DateTime, PgColKind::Timestamptz),
        "TIMESTAMPTZ[]" => (DataType::Array, PgColKind::TimestamptzArray),
        "BIT" | "VARBIT" => (DataType::Str, PgColKind::Bit),
        "BIT[]" | "VARBIT[]" => (DataType::Array, PgColKind::BitArray),
        "UUID" => (DataType::Uuid, PgColKind::Uuid),
        "UUID[]" => (DataType::Array, PgColKind::UuidArray),
        "VOID" => (DataType::Null, PgColKind::Void),
        _ => (DataType::Unknown, PgColKind::Unsupported),
    }
}

pub(crate) fn build_schema_and_decoders(
    columns: &[PgColumn],
    nullable: Option<&[Option<bool>]>,
) -> (Arc<ResultSchema>, Arc<[PgColKind]>, bool) {
    let mut infos = Vec::with_capacity(columns.len());
    let mut decoders = Vec::with_capacity(columns.len());
    let mut has_extras = false;

    for (idx, column) in columns.iter().enumerate() {
        let native_type = column.type_info().name();
        let (data_type, kind) = classify_pg_type(native_type);
        if kind.needs_extra_buffer() {
            has_extras = true;
        }
        let is_nullable = nullable.and_then(|slice| slice.get(idx).copied().flatten());
        infos.push(ColumnInfo::with_type(
            column.name(),
            data_type,
            native_type,
            is_nullable,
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
            PgColKind::Bool => {
                Ok(decode_opt::<bool>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Bool))
            }
            PgColKind::BoolArray => decode_array(&self.row, index, Value::Bool),
            PgColKind::Text => {
                Ok(decode_opt::<&str>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Str))
            }
            PgColKind::InternalChar => {
                let raw = self
                    .row
                    .try_get_raw(index)
                    .map_err(|error| IoError(error.to_string()))?;
                if raw.is_null() {
                    Ok(ValueRef::Null)
                } else {
                    let text = raw.as_str().map_err(|error| IoError(error.to_string()))?;
                    Ok(ValueRef::Str(text))
                }
            }
            PgColKind::TextArray => decode_array(&self.row, index, Value::String),
            PgColKind::Bytea => {
                Ok(decode_opt::<&[u8]>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Bytes))
            }
            PgColKind::ByteaArray => decode_array(&self.row, index, Value::Bytes),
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
            PgColKind::Oid => {
                Ok(decode_opt::<Oid>(&self.row, index)?
                    .map_or(ValueRef::Null, |v| ValueRef::U32(v.0)))
            }
            PgColKind::OidArray => decode_array(&self.row, index, |v: Oid| Value::U32(v.0)),
            PgColKind::Float4 => {
                Ok(decode_opt::<f32>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::F32))
            }
            PgColKind::Float4Array => decode_array(&self.row, index, Value::F32),
            PgColKind::Float8 => {
                Ok(decode_opt::<f64>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::F64))
            }
            PgColKind::Float8Array => decode_array(&self.row, index, Value::F64),
            PgColKind::Numeric => Ok(decode_opt::<rust_decimal::Decimal>(&self.row, index)?
                .map_or(ValueRef::Null, ValueRef::Decimal)),
            PgColKind::NumericArray => decode_array(&self.row, index, Value::Decimal),
            PgColKind::Json | PgColKind::Bit => Ok(self
                .extras
                .get(index)
                .and_then(Option::as_ref)
                .map_or(ValueRef::Null, Value::as_ref)),
            PgColKind::JsonArray => {
                decode_array::<serde_json::Value>(&self.row, index, Value::from)
            }
            PgColKind::Date => Ok(decode_opt::<NaiveDate>(&self.row, index)?
                .and_then(naive_date_to_jiff)
                .map_or(ValueRef::Null, ValueRef::Date)),
            PgColKind::DateArray => decode_array(&self.row, index, naive_date_to_value),
            PgColKind::Time => Ok(decode_opt::<NaiveTime>(&self.row, index)?
                .and_then(naive_time_to_jiff)
                .map_or(ValueRef::Null, ValueRef::Time)),
            PgColKind::TimeArray => decode_array(&self.row, index, naive_time_to_value),
            PgColKind::Timestamp => Ok(decode_opt::<NaiveDateTime>(&self.row, index)?
                .and_then(naive_date_time_to_jiff)
                .map_or(ValueRef::Null, ValueRef::DateTime)),
            PgColKind::TimestampArray => decode_array(&self.row, index, naive_date_time_to_value),
            PgColKind::Timestamptz => Ok(decode_opt::<chrono::DateTime<Utc>>(&self.row, index)?
                .and_then(|dt| naive_date_time_to_jiff(dt.naive_utc()))
                .map_or(ValueRef::Null, ValueRef::DateTime)),
            PgColKind::TimestamptzArray => {
                decode_array(&self.row, index, |v: chrono::DateTime<Utc>| {
                    naive_date_time_to_value(v.naive_utc())
                })
            }
            PgColKind::BitArray => {
                decode_array(&self.row, index, |v: BitVec| Value::String(bit_string(&v)))
            }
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

/// Streaming query result for the `PostgreSQL` (`sqlx`) driver holding at most one active `PgRow`.
pub struct PostgreSqlQueryResult<'c> {
    schema: Arc<ResultSchema>,
    decoders: Arc<[PgColKind]>,
    has_extras: bool,
    stream: Option<PgRowStream<'c>>,
    prefetched: Option<PgRow>,
    active: Option<PgRowView>,
}

impl std::fmt::Debug for PostgreSqlQueryResult<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PostgreSqlQueryResult")
            .field("schema", &self.schema)
            .field("has_prefetched", &self.prefetched.is_some())
            .field("has_active", &self.active.is_some())
            .finish_non_exhaustive()
    }
}

impl<'c> PostgreSqlQueryResult<'c> {
    pub(crate) const fn new(
        schema: Arc<ResultSchema>,
        decoders: Arc<[PgColKind]>,
        has_extras: bool,
        prefetched: Option<PgRow>,
        stream: Option<PgRowStream<'c>>,
    ) -> Self {
        Self {
            schema,
            decoders,
            has_extras,
            stream,
            prefetched,
            active: None,
        }
    }

    fn set_active_row(&mut self, row: PgRow) -> Result<()> {
        if self.decoders.is_empty() && !row.columns().is_empty() {
            let (schema, decoders, has_extras) = build_schema_and_decoders(row.columns(), None);
            self.schema = schema;
            self.decoders = decoders;
            self.has_extras = has_extras;
            self.active = None;
        }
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

impl QueryResult for PostgreSqlQueryResult<'_> {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(row) = this.prefetched.take() {
            return match this.set_active_row(row) {
                Ok(()) => Poll::Ready(Ok(true)),
                Err(err) => {
                    this.active = None;
                    this.stream = None;
                    Poll::Ready(Err(err))
                }
            };
        }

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
                Poll::Ready(Err(crate::driver::map_sqlx_error(&err)))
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

fn decode_opt<'r, T>(row: &'r PgRow, index: usize) -> Result<Option<T>>
where
    T: Decode<'r, sqlx::Postgres> + Type<sqlx::Postgres>,
{
    row.try_get::<Option<T>, usize>(index)
        .map_err(|error| IoError(error.to_string()))
}

fn decode_array<'r, T>(
    row: &'r PgRow,
    index: usize,
    to_value: impl Fn(T) -> Value,
) -> Result<ValueRef<'r>>
where
    Vec<T>: Decode<'r, sqlx::Postgres> + Type<sqlx::Postgres>,
{
    match decode_opt::<Vec<T>>(row, index)? {
        Some(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(to_value(item));
            }
            Ok(ValueRef::Array(ArrayRef::Owned(out.into_boxed_slice())))
        }
        None => Ok(ValueRef::Null),
    }
}

fn bit_string(value: &BitVec) -> String {
    let mut out = String::with_capacity(value.len());
    for bit in value {
        out.push(if bit { '1' } else { '0' });
    }
    out
}

fn naive_date_to_jiff(date: NaiveDate) -> Option<Date> {
    let year = i16::try_from(date.year()).ok()?;
    let month = i8::try_from(date.month()).ok()?;
    let day = i8::try_from(date.day()).ok()?;
    Date::new(year, month, day).ok()
}

fn naive_date_to_value(date: NaiveDate) -> Value {
    naive_date_to_jiff(date).map_or(Value::Null, Value::Date)
}

fn naive_time_to_jiff(time: NaiveTime) -> Option<Time> {
    let hour = i8::try_from(time.hour()).ok()?;
    let minute = i8::try_from(time.minute()).ok()?;
    let second = i8::try_from(time.second()).ok()?;
    let nanosecond = i32::try_from(time.nanosecond()).ok()?;
    Time::new(hour, minute, second, nanosecond).ok()
}

fn naive_time_to_value(time: NaiveTime) -> Value {
    naive_time_to_jiff(time).map_or(Value::Null, Value::Time)
}

fn naive_date_time_to_jiff(date_time: NaiveDateTime) -> Option<DateTime> {
    let date = naive_date_to_jiff(date_time.date())?;
    let time = naive_time_to_jiff(date_time.time())?;
    Some(DateTime::from_parts(date, time))
}

fn naive_date_time_to_value(date_time: NaiveDateTime) -> Value {
    naive_date_time_to_jiff(date_time).map_or(Value::Null, Value::DateTime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use rsql_driver::QueryResultExt;

    #[test]
    fn test_classify_pg_type_all_variants() {
        let cases = [
            ("BOOL", DataType::Bool, PgColKind::Bool, false),
            ("BOOL[]", DataType::Array, PgColKind::BoolArray, false),
            ("CHAR", DataType::Str, PgColKind::Text, false),
            ("BPCHAR", DataType::Str, PgColKind::Text, false),
            ("NAME", DataType::Str, PgColKind::Text, false),
            ("TEXT", DataType::Str, PgColKind::Text, false),
            ("VARCHAR", DataType::Str, PgColKind::Text, false),
            ("\"CHAR\"", DataType::Str, PgColKind::InternalChar, false),
            ("CHAR[]", DataType::Array, PgColKind::TextArray, false),
            ("BPCHAR[]", DataType::Array, PgColKind::TextArray, false),
            ("\"CHAR\"[]", DataType::Array, PgColKind::TextArray, false),
            ("NAME[]", DataType::Array, PgColKind::TextArray, false),
            ("TEXT[]", DataType::Array, PgColKind::TextArray, false),
            ("VARCHAR[]", DataType::Array, PgColKind::TextArray, false),
            ("BYTEA", DataType::Bytes, PgColKind::Bytea, false),
            ("BYTEA[]", DataType::Array, PgColKind::ByteaArray, false),
            ("INT2", DataType::I16, PgColKind::Int2, false),
            ("INT2[]", DataType::Array, PgColKind::Int2Array, false),
            ("INT4", DataType::I32, PgColKind::Int4, false),
            ("INT4[]", DataType::Array, PgColKind::Int4Array, false),
            ("INT8", DataType::I64, PgColKind::Int8, false),
            ("INT8[]", DataType::Array, PgColKind::Int8Array, false),
            ("OID", DataType::U32, PgColKind::Oid, false),
            ("OID[]", DataType::Array, PgColKind::OidArray, false),
            ("FLOAT4", DataType::F32, PgColKind::Float4, false),
            ("FLOAT4[]", DataType::Array, PgColKind::Float4Array, false),
            ("FLOAT8", DataType::F64, PgColKind::Float8, false),
            ("FLOAT8[]", DataType::Array, PgColKind::Float8Array, false),
            ("NUMERIC", DataType::Decimal, PgColKind::Numeric, false),
            ("NUMERIC[]", DataType::Array, PgColKind::NumericArray, false),
            ("JSON", DataType::Map, PgColKind::Json, true),
            ("JSONB", DataType::Map, PgColKind::Json, true),
            ("JSON[]", DataType::Array, PgColKind::JsonArray, false),
            ("JSONB[]", DataType::Array, PgColKind::JsonArray, false),
            ("DATE", DataType::Date, PgColKind::Date, false),
            ("DATE[]", DataType::Array, PgColKind::DateArray, false),
            ("TIME", DataType::Time, PgColKind::Time, false),
            ("TIMETZ", DataType::Time, PgColKind::Time, false),
            ("TIME[]", DataType::Array, PgColKind::TimeArray, false),
            ("TIMETZ[]", DataType::Array, PgColKind::TimeArray, false),
            ("TIMESTAMP", DataType::DateTime, PgColKind::Timestamp, false),
            (
                "TIMESTAMP[]",
                DataType::Array,
                PgColKind::TimestampArray,
                false,
            ),
            (
                "TIMESTAMPTZ",
                DataType::DateTime,
                PgColKind::Timestamptz,
                false,
            ),
            (
                "TIMESTAMPTZ[]",
                DataType::Array,
                PgColKind::TimestamptzArray,
                false,
            ),
            ("BIT", DataType::Str, PgColKind::Bit, true),
            ("VARBIT", DataType::Str, PgColKind::Bit, true),
            ("BIT[]", DataType::Array, PgColKind::BitArray, false),
            ("VARBIT[]", DataType::Array, PgColKind::BitArray, false),
            ("UUID", DataType::Uuid, PgColKind::Uuid, false),
            ("UUID[]", DataType::Array, PgColKind::UuidArray, false),
            ("VOID", DataType::Null, PgColKind::Void, false),
            ("XML", DataType::Unknown, PgColKind::Unsupported, false),
        ];

        for (name, expected_dt, expected_kind, expected_extra) in cases {
            let (dt, kind) = classify_pg_type(name);
            assert_eq!(dt, expected_dt, "type {name}");
            assert_eq!(kind, expected_kind, "type {name}");
            assert_eq!(kind.needs_extra_buffer(), expected_extra);
        }
    }

    #[test]
    fn test_helpers_bit_string_and_temporals() {
        let (schema, decoders, has_extras) = build_schema_and_decoders(&[], None);
        assert!(schema.is_empty());
        assert!(decoders.is_empty());
        assert!(!has_extras);

        let mut bits = BitVec::new();
        bits.push(true);
        bits.push(false);
        assert_eq!(bit_string(&bits), "10");

        if let Some(d) = NaiveDate::from_ymd_opt(2024, 5, 6) {
            assert_eq!(
                naive_date_to_value(d),
                Value::Date(Date::constant(2024, 5, 6))
            );
        }
        if let Some(huge) = NaiveDate::from_ymd_opt(40_000, 1, 1) {
            assert_eq!(naive_date_to_value(huge), Value::Null);
        }
        if let Some(t) = NaiveTime::from_hms_nano_opt(7, 8, 9, 100) {
            assert_eq!(
                naive_time_to_value(t),
                Value::Time(Time::constant(7, 8, 9, 100))
            );
        }
        if let Some(leap) = NaiveTime::from_hms_nano_opt(23, 59, 59, 1_500_000_000) {
            assert_eq!(naive_time_to_value(leap), Value::Null);
        }
        if let (Some(d), Some(t)) = (
            NaiveDate::from_ymd_opt(2024, 5, 6),
            NaiveTime::from_hms_nano_opt(7, 8, 9, 100),
        ) {
            assert_eq!(
                naive_date_time_to_value(NaiveDateTime::new(d, t)),
                Value::DateTime(DateTime::constant(2024, 5, 6, 7, 8, 9, 100))
            );
        }
        if let (Some(d), Some(t)) = (
            NaiveDate::from_ymd_opt(40_000, 1, 1),
            NaiveTime::from_hms_nano_opt(7, 8, 9, 100),
        ) {
            assert_eq!(
                naive_date_time_to_value(NaiveDateTime::new(d, t)),
                Value::Null
            );
        }
    }

    #[tokio::test]
    async fn test_query_result_empty_and_error_streams() -> Result<()> {
        let err_stream: PgRowStream<'static> = Box::pin(stream::iter([Err(
            sqlx::Error::Protocol("broken".to_string()),
        )]));
        let mut failing = PostgreSqlQueryResult::new(
            ResultSchema::empty(),
            Arc::from([]),
            false,
            None,
            Some(err_stream),
        );
        assert!(failing.next().await.is_err());
        assert!(failing.next().await?.is_none());

        let empty_stream: PgRowStream<'static> = Box::pin(stream::empty());
        let mut drained = PostgreSqlQueryResult::new(
            ResultSchema::empty(),
            Arc::from([]),
            false,
            None,
            Some(empty_stream),
        );
        assert!(drained.next().await?.is_none());
        Ok(())
    }
}
