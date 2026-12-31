use bit_vec::BitVec;
use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use futures_util::Stream;
use jiff::civil::{Date, DateTime, Time};
use rsql_driver::{
    ColumnInfo, DataType, Error, FromSql, QueryResult, Result, ResultSchema, Row, TypedQueryResult,
    Value, ValueRef,
};
use sqlx::postgres::types::{Oid, PgTimeTz};
use sqlx::postgres::{PgColumn, PgHasArrayType, PgRow, PgTypeInfo, PgValueFormat, PgValueRef};
use sqlx::{
    Column, Decode, Postgres, Row as SqlxRow, Type as SqlxType, TypeInfo, ValueRef as SqlxValueRef,
};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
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
    InternalCharArray,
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
    Jsonb,
    JsonArray,
    Date,
    DateArray,
    Time,
    Timetz,
    TimeArray,
    TimetzArray,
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
        matches!(
            self,
            Self::Bit
                | Self::InternalChar
                | Self::InternalCharArray
                | Self::Timetz
                | Self::BoolArray
                | Self::TextArray
                | Self::ByteaArray
                | Self::Int2Array
                | Self::Int4Array
                | Self::Int8Array
                | Self::OidArray
                | Self::Float4Array
                | Self::Float8Array
                | Self::NumericArray
                | Self::JsonArray
                | Self::DateArray
                | Self::TimeArray
                | Self::TimetzArray
                | Self::TimestampArray
                | Self::TimestamptzArray
                | Self::BitArray
                | Self::UuidArray
        )
    }
}

pub(crate) fn classify_pg_type(type_name: &str) -> (DataType, PgColKind) {
    match type_name {
        "BOOL" => (DataType::Bool, PgColKind::Bool),
        "BOOL[]" => (DataType::Array, PgColKind::BoolArray),
        "CHAR" | "BPCHAR" | "NAME" | "TEXT" | "VARCHAR" => (DataType::Str, PgColKind::Text),
        "\"CHAR\"" => (DataType::Str, PgColKind::InternalChar),
        "\"CHAR\"[]" => (DataType::Array, PgColKind::InternalCharArray),
        "CHAR[]" | "BPCHAR[]" | "NAME[]" | "TEXT[]" | "VARCHAR[]" => {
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
        "JSON" => (DataType::Map, PgColKind::Json),
        "JSONB" => (DataType::Map, PgColKind::Jsonb),
        "JSON[]" | "JSONB[]" => (DataType::Array, PgColKind::JsonArray),
        "DATE" => (DataType::Date, PgColKind::Date),
        "DATE[]" => (DataType::Array, PgColKind::DateArray),
        "TIME" => (DataType::Time, PgColKind::Time),
        "TIMETZ" => (DataType::Str, PgColKind::Timetz),
        "TIME[]" => (DataType::Array, PgColKind::TimeArray),
        "TIMETZ[]" => (DataType::Array, PgColKind::TimetzArray),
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

/// Concrete zero-copy row view over a `sqlx::postgres::PgRow`.
///
/// JSON/JSONB columns borrow raw UTF-8 JSON straight from the wire buffer as [`ValueRef::Json`]
/// without heap allocation or parsing. Complex array/bit columns decode lazily per-column via
/// [`OnceLock`].
#[derive(Debug)]
pub struct PgRowView {
    row: PgRow,
    schema: Arc<ResultSchema>,
    decoders: Arc<[PgColKind]>,
    extras: Vec<OnceLock<Option<Value>>>,
}

impl PgRowView {
    pub(crate) fn new(
        row: PgRow,
        schema: Arc<ResultSchema>,
        decoders: Arc<[PgColKind]>,
        has_extras: bool,
    ) -> Self {
        let mut extras = Vec::new();
        if has_extras {
            extras.resize_with(decoders.len(), OnceLock::new);
        }
        Self {
            row,
            schema,
            decoders,
            extras,
        }
    }

    #[cfg(test)]
    pub(crate) const fn raw_row(&self) -> &PgRow {
        &self.row
    }

    pub(crate) fn replace_row(&mut self, row: PgRow, has_extras: bool) {
        self.row = row;
        if has_extras {
            if self.extras.len() != self.decoders.len() {
                self.extras.resize_with(self.decoders.len(), OnceLock::new);
            }
            for slot in &mut self.extras {
                drop(slot.take());
            }
        }
    }

    #[inline]
    fn kind_at(&self, index: usize) -> Result<PgColKind> {
        self.decoders
            .get(index)
            .copied()
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))
    }

    pub(crate) fn get_or_decode_extra(
        &self,
        index: usize,
        kind: PgColKind,
    ) -> Result<ValueRef<'_>> {
        let slot = self
            .extras
            .get(index)
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))?;
        if let Some(cached) = slot.get() {
            return Ok(cached.as_ref().map_or(ValueRef::Null, Value::as_ref));
        }
        let decoded = decode_extra_value(&self.row, index, kind)?;
        let stored = slot.get_or_init(|| decoded);
        Ok(stored.as_ref().map_or(ValueRef::Null, Value::as_ref))
    }

    #[inline]
    pub(crate) fn decode_raw_json(&self, index: usize, is_jsonb: bool) -> Result<Option<&str>> {
        let raw = self.row.try_get_raw(index).map_err(Error::decode_from)?;
        if raw.is_null() {
            return Ok(None);
        }
        let bytes = raw.as_bytes().map_err(Error::decode_from)?;
        let json_bytes = if is_jsonb && matches!(raw.format(), PgValueFormat::Binary) {
            bytes
                .strip_prefix(&[1])
                .ok_or_else(|| Error::decode("unsupported JSONB payload format"))?
        } else {
            bytes
        };
        let text = std::str::from_utf8(json_bytes)?;
        Ok(Some(text))
    }
}

impl Row for PgRowView {
    #[inline]
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    #[inline]
    fn len(&self) -> usize {
        self.decoders.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let kind = self.kind_at(index)?;

        match kind {
            PgColKind::Bool => {
                Ok(decode_opt::<bool>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Bool))
            }
            PgColKind::Text => {
                Ok(decode_opt::<&str>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Str))
            }
            PgColKind::Bytea => {
                Ok(decode_opt::<&[u8]>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Bytes))
            }
            PgColKind::Int2 => {
                Ok(decode_opt::<i16>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::I16))
            }
            PgColKind::Int4 => {
                Ok(decode_opt::<i32>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::I32))
            }
            PgColKind::Int8 => {
                Ok(decode_opt::<i64>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::I64))
            }
            PgColKind::Oid => {
                Ok(decode_opt::<Oid>(&self.row, index)?
                    .map_or(ValueRef::Null, |v| ValueRef::U32(v.0)))
            }
            PgColKind::Float4 => {
                Ok(decode_opt::<f32>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::F32))
            }
            PgColKind::Float8 => {
                Ok(decode_opt::<f64>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::F64))
            }
            PgColKind::Numeric => Ok(decode_opt::<rust_decimal::Decimal>(&self.row, index)?
                .map_or(ValueRef::Null, ValueRef::Decimal)),
            PgColKind::Json => Ok(self
                .decode_raw_json(index, false)?
                .map_or(ValueRef::Null, ValueRef::Json)),
            PgColKind::Jsonb => Ok(self
                .decode_raw_json(index, true)?
                .map_or(ValueRef::Null, ValueRef::Json)),
            PgColKind::Bit
            | PgColKind::InternalChar
            | PgColKind::InternalCharArray
            | PgColKind::Timetz
            | PgColKind::BoolArray
            | PgColKind::TextArray
            | PgColKind::ByteaArray
            | PgColKind::Int2Array
            | PgColKind::Int4Array
            | PgColKind::Int8Array
            | PgColKind::OidArray
            | PgColKind::Float4Array
            | PgColKind::Float8Array
            | PgColKind::NumericArray
            | PgColKind::JsonArray
            | PgColKind::DateArray
            | PgColKind::TimeArray
            | PgColKind::TimetzArray
            | PgColKind::TimestampArray
            | PgColKind::TimestamptzArray
            | PgColKind::BitArray
            | PgColKind::UuidArray => self.get_or_decode_extra(index, kind),
            PgColKind::Date => match decode_opt::<NaiveDate>(&self.row, index)? {
                Some(d) => Ok(ValueRef::Date(naive_date_to_jiff(d)?)),
                None => Ok(ValueRef::Null),
            },
            PgColKind::Time => match decode_opt::<NaiveTime>(&self.row, index)? {
                Some(t) => Ok(ValueRef::Time(naive_time_to_jiff(t)?)),
                None => Ok(ValueRef::Null),
            },
            PgColKind::Timestamp => match decode_opt::<NaiveDateTime>(&self.row, index)? {
                Some(dt) => Ok(ValueRef::DateTime(naive_date_time_to_jiff(dt)?)),
                None => Ok(ValueRef::Null),
            },
            PgColKind::Timestamptz => {
                match decode_opt::<chrono::DateTime<Utc>>(&self.row, index)? {
                    Some(dt) => Ok(ValueRef::DateTime(naive_date_time_to_jiff(dt.naive_utc())?)),
                    None => Ok(ValueRef::Null),
                }
            }
            PgColKind::Uuid => {
                Ok(decode_opt::<Uuid>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Uuid))
            }
            PgColKind::Void => Ok(ValueRef::Null),
            PgColKind::Unsupported => {
                let col = self.schema.column(index);
                Err(Error::unsupported_column_type(
                    col.map_or_else(String::new, |c| c.name().to_string()),
                    col.map_or_else(String::new, |c| c.native_type().to_string()),
                ))
            }
        }
    }

    #[inline]
    fn is_null(&self, index: usize) -> Result<bool> {
        let kind = self.kind_at(index)?;
        if kind == PgColKind::Void {
            return Ok(true);
        }
        let raw = self.row.try_get_raw(index).map_err(Error::decode_from)?;
        Ok(raw.is_null())
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        if self.kind_at(index)? == PgColKind::Bool {
            return decode_opt::<bool>(&self.row, index);
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => bool::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        match self.kind_at(index)? {
            PgColKind::Int4 => decode_opt::<i32>(&self.row, index),
            PgColKind::Int2 => Ok(decode_opt::<i16>(&self.row, index)?.map(i32::from)),
            _ => match self.get_ref(index)? {
                ValueRef::Null => Ok(None),
                value => i32::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        match self.kind_at(index)? {
            PgColKind::Int8 => decode_opt::<i64>(&self.row, index),
            PgColKind::Int4 => Ok(decode_opt::<i32>(&self.row, index)?.map(i64::from)),
            PgColKind::Int2 => Ok(decode_opt::<i16>(&self.row, index)?.map(i64::from)),
            PgColKind::Oid => Ok(decode_opt::<Oid>(&self.row, index)?.map(|v| i64::from(v.0))),
            _ => match self.get_ref(index)? {
                ValueRef::Null => Ok(None),
                value => i64::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        if self.kind_at(index)? == PgColKind::Float4 {
            return decode_opt::<f32>(&self.row, index);
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => f32::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        match self.kind_at(index)? {
            PgColKind::Float8 => decode_opt::<f64>(&self.row, index),
            PgColKind::Float4 => Ok(decode_opt::<f32>(&self.row, index)?.map(f64::from)),
            _ => match self.get_ref(index)? {
                ValueRef::Null => Ok(None),
                value => f64::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        match self.kind_at(index)? {
            PgColKind::Text => decode_opt::<&str>(&self.row, index),
            PgColKind::Json => self.decode_raw_json(index, false),
            PgColKind::Jsonb => self.decode_raw_json(index, true),
            _ => match self.get_ref(index)? {
                ValueRef::Null => Ok(None),
                value => <&str>::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        if self.kind_at(index)? == PgColKind::Bytea {
            return decode_opt::<&[u8]>(&self.row, index);
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => <&[u8]>::from_value_ref(value).map(Some),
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

    fn set_active_row(&mut self, row: PgRow) {
        if self.active.is_none()
            && !row.columns().is_empty()
            && !schema_matches_pg_columns(&self.schema, &self.decoders, row.columns())
        {
            let (schema, decoders, has_extras) = build_schema_and_decoders(row.columns(), None);
            self.schema = schema;
            self.decoders = decoders;
            self.has_extras = has_extras;
        }
        if let Some(view) = &mut self.active {
            view.replace_row(row, self.has_extras);
        } else {
            self.active = Some(PgRowView::new(
                row,
                Arc::clone(&self.schema),
                Arc::clone(&self.decoders),
                self.has_extras,
            ));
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
            this.set_active_row(row);
            return Poll::Ready(Ok(true));
        }

        let Some(stream) = &mut this.stream else {
            this.active = None;
            return Poll::Ready(Ok(false));
        };

        match stream.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(row))) => {
                this.set_active_row(row);
                Poll::Ready(Ok(true))
            }
            Poll::Ready(Some(Err(err))) => {
                this.active = None;
                this.stream = None;
                Poll::Ready(Err(crate::driver::map_sqlx_error(err)))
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

impl TypedQueryResult for PostgreSqlQueryResult<'_> {
    type Row<'r>
        = PgRowView
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&PgRowView> {
        self.active.as_ref()
    }
}

pub(crate) fn schema_matches_pg_columns(
    schema: &ResultSchema,
    decoders: &[PgColKind],
    columns: &[PgColumn],
) -> bool {
    if decoders.len() != columns.len() || schema.len() != columns.len() {
        return false;
    }
    schema.columns().iter().zip(columns).all(|(info, col)| {
        info.name() == col.name() && info.native_type() == col.type_info().name()
    })
}

pub(crate) fn decode_extra_value(
    row: &PgRow,
    idx: usize,
    kind: PgColKind,
) -> Result<Option<Value>> {
    let val = match kind {
        PgColKind::Bit => decode_opt::<BitVec>(row, idx)?
            .map_or(Value::Null, |bits| Value::String(bit_string(&bits))),
        PgColKind::InternalChar => decode_opt::<i8>(row, idx)?.map_or(Value::Null, |byte| {
            Value::String(char::from(byte.cast_unsigned()).to_string())
        }),
        PgColKind::InternalCharArray => decode_array_value(row, idx, |byte: i8| {
            Value::String(char::from(byte.cast_unsigned()).to_string())
        })?,
        PgColKind::Timetz => {
            decode_opt::<RawPgTimeTz>(row, idx)?.map_or(Value::Null, |tz| Value::String(tz.0))
        }
        PgColKind::BoolArray => decode_array_value(row, idx, Value::Bool)?,
        PgColKind::TextArray => decode_array_value(row, idx, Value::String)?,
        PgColKind::ByteaArray => decode_array_value(row, idx, Value::Bytes)?,
        PgColKind::Int2Array => decode_array_value(row, idx, Value::I16)?,
        PgColKind::Int4Array => decode_array_value(row, idx, Value::I32)?,
        PgColKind::Int8Array => decode_array_value(row, idx, Value::I64)?,
        PgColKind::OidArray => decode_array_value(row, idx, |v: Oid| Value::U32(v.0))?,
        PgColKind::Float4Array => decode_array_value(row, idx, Value::F32)?,
        PgColKind::Float8Array => decode_array_value(row, idx, Value::F64)?,
        PgColKind::NumericArray => decode_array_value(row, idx, Value::Decimal)?,
        PgColKind::JsonArray => decode_array_value::<serde_json::Value>(row, idx, Value::from)?,
        PgColKind::DateArray => decode_array_try_value(row, idx, naive_date_to_value)?,
        PgColKind::TimeArray => decode_array_try_value(row, idx, naive_time_to_value)?,
        PgColKind::TimetzArray => {
            decode_array_value(row, idx, |v: RawPgTimeTz| Value::String(v.0))?
        }
        PgColKind::TimestampArray => decode_array_try_value(row, idx, naive_date_time_to_value)?,
        PgColKind::TimestamptzArray => {
            decode_array_try_value(row, idx, |v: chrono::DateTime<Utc>| {
                naive_date_time_to_value(v.naive_utc())
            })?
        }
        PgColKind::BitArray => {
            decode_array_value(row, idx, |v: BitVec| Value::String(bit_string(&v)))?
        }
        PgColKind::UuidArray => decode_array_value(row, idx, Value::Uuid)?,
        _ => return Ok(None),
    };
    Ok(Some(val))
}

/// Decoder for `PostgreSQL` `TIMETZ` that preserves the timezone offset and supports `24:00:00`.
struct RawPgTimeTz(String);

impl SqlxType<Postgres> for RawPgTimeTz {
    fn type_info() -> PgTypeInfo {
        <PgTimeTz<NaiveTime, chrono::FixedOffset> as SqlxType<Postgres>>::type_info()
    }
}

impl PgHasArrayType for RawPgTimeTz {
    fn array_type_info() -> PgTypeInfo {
        <PgTimeTz<NaiveTime, chrono::FixedOffset> as PgHasArrayType>::array_type_info()
    }
}

impl<'r> Decode<'r, Postgres> for RawPgTimeTz {
    #[expect(
        clippy::big_endian_bytes,
        reason = "PostgreSQL binary wire protocol encodes TIMETZ in big-endian byte order"
    )]
    fn decode(value: PgValueRef<'r>) -> core::result::Result<Self, sqlx::error::BoxDynError> {
        match value.format() {
            PgValueFormat::Text => Ok(Self(value.as_str()?.to_string())),
            PgValueFormat::Binary => {
                let raw = value.as_bytes()?;
                if raw.len() != 12 {
                    return Err(format!("invalid TIMETZ payload length {}", raw.len()).into());
                }
                let micros_bytes: [u8; 8] =
                    raw.get(..8).ok_or("invalid TIMETZ payload")?.try_into()?;
                let offset_bytes: [u8; 4] =
                    raw.get(8..12).ok_or("invalid TIMETZ payload")?.try_into()?;
                let micros = i64::from_be_bytes(micros_bytes);
                let offset_west_secs = i32::from_be_bytes(offset_bytes);
                format_pg_timetz(micros, offset_west_secs).map(Self)
            }
        }
    }
}

fn format_pg_timetz(
    micros: i64,
    offset_west_secs: i32,
) -> core::result::Result<String, sqlx::error::BoxDynError> {
    use std::fmt::Write;
    if !(0..=86_400_000_000).contains(&micros) {
        return Err(format!("TIMETZ microseconds out of range: {micros}").into());
    }
    let east_secs = -i64::from(offset_west_secs);
    if east_secs.abs() >= 86_400 {
        return Err(format!("TIMETZ offset out of range: {offset_west_secs}s").into());
    }
    let micros_u = micros.cast_unsigned();
    let total_secs = micros_u / 1_000_000;
    let subsec_micros = micros_u % 1_000_000;
    let hour = total_secs / 3_600;
    let minute = (total_secs % 3_600) / 60;
    let second = total_secs % 60;

    let sign = if east_secs >= 0 { '+' } else { '-' };
    let abs_off = east_secs.unsigned_abs();
    let off_h = abs_off / 3_600;
    let off_m = (abs_off % 3_600) / 60;
    let off_s = abs_off % 60;

    let mut out = if subsec_micros == 0 {
        format!("{hour:02}:{minute:02}:{second:02}")
    } else {
        let frac = format!("{subsec_micros:06}");
        let trimmed = frac.trim_end_matches('0');
        format!("{hour:02}:{minute:02}:{second:02}.{trimmed}")
    };
    if off_s == 0 {
        write!(&mut out, "{sign}{off_h:02}:{off_m:02}")?;
    } else {
        write!(&mut out, "{sign}{off_h:02}:{off_m:02}:{off_s:02}")?;
    }
    Ok(out)
}

#[inline]
pub(crate) fn decode_opt<'r, T>(row: &'r PgRow, index: usize) -> Result<Option<T>>
where
    T: Decode<'r, Postgres>,
{
    let raw = row.try_get_raw(index).map_err(Error::decode_from)?;
    if raw.is_null() {
        return Ok(None);
    }
    T::decode(raw).map(Some).map_err(Error::decode_from)
}

fn decode_array_value<'r, T>(
    row: &'r PgRow,
    index: usize,
    to_value: impl Fn(T) -> Value,
) -> Result<Value>
where
    Vec<Option<T>>: Decode<'r, Postgres>,
{
    decode_array_try_value(row, index, |item| Ok(to_value(item)))
}

fn decode_array_try_value<'r, T>(
    row: &'r PgRow,
    index: usize,
    to_value: impl Fn(T) -> Result<Value>,
) -> Result<Value>
where
    Vec<Option<T>>: Decode<'r, Postgres>,
{
    match decode_opt::<Vec<Option<T>>>(row, index)? {
        Some(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Some(val) => out.push(to_value(val)?),
                    None => out.push(Value::Null),
                }
            }
            Ok(Value::Array(out))
        }
        None => Ok(Value::Null),
    }
}

fn bit_string(value: &BitVec) -> String {
    let mut out = String::with_capacity(value.len());
    for bit in value {
        out.push(if bit { '1' } else { '0' });
    }
    out
}

fn naive_date_to_jiff(date: NaiveDate) -> Result<Date> {
    let year = i16::try_from(date.year()).map_err(|error| {
        Error::conversion(format!("PostgreSQL date out of range ({date}): {error}"))
    })?;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "NaiveDate month (1..=12) and day (1..=31) always fit in i8"
    )]
    let (month, day) = (date.month() as i8, date.day() as i8);
    Date::new(year, month, day)
        .map_err(|error| Error::conversion(format!("invalid PostgreSQL date {date}: {error}")))
}

fn naive_date_to_value(date: NaiveDate) -> Result<Value> {
    naive_date_to_jiff(date).map(Value::Date)
}

fn naive_time_to_jiff(time: NaiveTime) -> Result<Time> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        reason = "NaiveTime h/m/s (0..=59) fit in i8 and nanosecond (0..=1_999_999_999) fits in i32"
    )]
    let (hour, minute, second, nanosecond) = (
        time.hour() as i8,
        time.minute() as i8,
        time.second() as i8,
        time.nanosecond() as i32,
    );
    Time::new(hour, minute, second, nanosecond)
        .map_err(|error| Error::conversion(format!("invalid PostgreSQL time {time}: {error}")))
}

fn naive_time_to_value(time: NaiveTime) -> Result<Value> {
    naive_time_to_jiff(time).map(Value::Time)
}

fn naive_date_time_to_jiff(date_time: NaiveDateTime) -> Result<DateTime> {
    let date = naive_date_to_jiff(date_time.date())?;
    let time = naive_time_to_jiff(date_time.time())?;
    Ok(DateTime::from_parts(date, time))
}

fn naive_date_time_to_value(date_time: NaiveDateTime) -> Result<Value> {
    naive_date_time_to_jiff(date_time).map(Value::DateTime)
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
            ("BOOL[]", DataType::Array, PgColKind::BoolArray, true),
            ("CHAR", DataType::Str, PgColKind::Text, false),
            ("BPCHAR", DataType::Str, PgColKind::Text, false),
            ("NAME", DataType::Str, PgColKind::Text, false),
            ("TEXT", DataType::Str, PgColKind::Text, false),
            ("VARCHAR", DataType::Str, PgColKind::Text, false),
            ("\"CHAR\"", DataType::Str, PgColKind::InternalChar, true),
            ("CHAR[]", DataType::Array, PgColKind::TextArray, true),
            ("BPCHAR[]", DataType::Array, PgColKind::TextArray, true),
            (
                "\"CHAR\"[]",
                DataType::Array,
                PgColKind::InternalCharArray,
                true,
            ),
            ("NAME[]", DataType::Array, PgColKind::TextArray, true),
            ("TEXT[]", DataType::Array, PgColKind::TextArray, true),
            ("VARCHAR[]", DataType::Array, PgColKind::TextArray, true),
            ("BYTEA", DataType::Bytes, PgColKind::Bytea, false),
            ("BYTEA[]", DataType::Array, PgColKind::ByteaArray, true),
            ("INT2", DataType::I16, PgColKind::Int2, false),
            ("INT2[]", DataType::Array, PgColKind::Int2Array, true),
            ("INT4", DataType::I32, PgColKind::Int4, false),
            ("INT4[]", DataType::Array, PgColKind::Int4Array, true),
            ("INT8", DataType::I64, PgColKind::Int8, false),
            ("INT8[]", DataType::Array, PgColKind::Int8Array, true),
            ("OID", DataType::U32, PgColKind::Oid, false),
            ("OID[]", DataType::Array, PgColKind::OidArray, true),
            ("FLOAT4", DataType::F32, PgColKind::Float4, false),
            ("FLOAT4[]", DataType::Array, PgColKind::Float4Array, true),
            ("FLOAT8", DataType::F64, PgColKind::Float8, false),
            ("FLOAT8[]", DataType::Array, PgColKind::Float8Array, true),
            ("NUMERIC", DataType::Decimal, PgColKind::Numeric, false),
            ("NUMERIC[]", DataType::Array, PgColKind::NumericArray, true),
            ("JSON", DataType::Map, PgColKind::Json, false),
            ("JSONB", DataType::Map, PgColKind::Jsonb, false),
            ("JSON[]", DataType::Array, PgColKind::JsonArray, true),
            ("JSONB[]", DataType::Array, PgColKind::JsonArray, true),
            ("DATE", DataType::Date, PgColKind::Date, false),
            ("DATE[]", DataType::Array, PgColKind::DateArray, true),
            ("TIME", DataType::Time, PgColKind::Time, false),
            ("TIMETZ", DataType::Str, PgColKind::Timetz, true),
            ("TIME[]", DataType::Array, PgColKind::TimeArray, true),
            ("TIMETZ[]", DataType::Array, PgColKind::TimetzArray, true),
            ("TIMESTAMP", DataType::DateTime, PgColKind::Timestamp, false),
            (
                "TIMESTAMP[]",
                DataType::Array,
                PgColKind::TimestampArray,
                true,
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
                true,
            ),
            ("BIT", DataType::Str, PgColKind::Bit, true),
            ("VARBIT", DataType::Str, PgColKind::Bit, true),
            ("BIT[]", DataType::Array, PgColKind::BitArray, true),
            ("VARBIT[]", DataType::Array, PgColKind::BitArray, true),
            ("UUID", DataType::Uuid, PgColKind::Uuid, false),
            ("UUID[]", DataType::Array, PgColKind::UuidArray, true),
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
    fn test_helpers_bit_string_and_temporals() -> Result<()> {
        let (schema, decoders, has_extras) = build_schema_and_decoders(&[], None);
        assert!(schema.is_empty());
        assert!(decoders.is_empty());
        assert!(!has_extras);

        let mut bits = BitVec::new();
        bits.push(true);
        bits.push(false);
        assert_eq!(bit_string(&bits), "10");

        let date = NaiveDate::from_ymd_opt(2024, 5, 6).expect("date");
        let huge = NaiveDate::from_ymd_opt(40_000, 1, 1).expect("year outside i16");
        let over_jiff = NaiveDate::from_ymd_opt(15_000, 1, 1).expect("year outside jiff");
        assert_eq!(
            naive_date_to_value(date)?,
            Value::Date(Date::constant(2024, 5, 6))
        );
        assert!(naive_date_to_value(huge).is_err());
        assert!(naive_date_to_value(over_jiff).is_err());

        let time = NaiveTime::from_hms_nano_opt(7, 8, 9, 100).expect("time");
        let leap = NaiveTime::from_hms_nano_opt(23, 59, 59, 1_500_000_000).expect("leap second");
        assert_eq!(
            naive_time_to_value(time)?,
            Value::Time(Time::constant(7, 8, 9, 100))
        );
        assert!(naive_time_to_value(leap).is_err());
        assert_eq!(
            naive_date_time_to_value(NaiveDateTime::new(date, time))?,
            Value::DateTime(DateTime::constant(2024, 5, 6, 7, 8, 9, 100))
        );
        assert!(naive_date_time_to_value(NaiveDateTime::new(huge, time)).is_err());
        Ok(())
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
