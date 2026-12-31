use bit_vec::BitVec;
use futures_util::Stream;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::TimeZone;
use rsql_driver::{
    ColumnInfo, DataType, Error, FromSql as RsqlFromSql, QueryResult, Result, ResultSchema, Row,
    TypedQueryResult, Value, ValueRef,
};
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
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
    InternalCharArray,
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
    Timetz,
    TimeArray,
    TimetzArray,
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
        matches!(
            self,
            Self::Bit
                | Self::InternalChar
                | Self::InternalCharArray
                | Self::Timetz
                | Self::BitArray
                | Self::BoolArray
                | Self::Int2Array
                | Self::Int4Array
                | Self::Int8Array
                | Self::Float4Array
                | Self::Float8Array
                | Self::TextArray
                | Self::NumericArray
                | Self::JsonArray
                | Self::ByteaArray
                | Self::DateArray
                | Self::TimeArray
                | Self::TimetzArray
                | Self::TimestampArray
                | Self::TimestamptzArray
                | Self::OidArray
                | Self::UuidArray
        )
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
        Type::CHAR_ARRAY => (DataType::Array, PgColKind::InternalCharArray),
        Type::TEXT_ARRAY | Type::VARCHAR_ARRAY | Type::BPCHAR_ARRAY | Type::NAME_ARRAY => {
            (DataType::Array, PgColKind::TextArray)
        }
        Type::NUMERIC => (DataType::Decimal, PgColKind::Numeric),
        Type::NUMERIC_ARRAY => (DataType::Array, PgColKind::NumericArray),
        Type::JSON | Type::JSONB => (DataType::Map, PgColKind::Json),
        Type::JSON_ARRAY | Type::JSONB_ARRAY => (DataType::Array, PgColKind::JsonArray),
        Type::BYTEA => (DataType::Bytes, PgColKind::Bytea),
        Type::BYTEA_ARRAY => (DataType::Array, PgColKind::ByteaArray),
        Type::DATE => (DataType::Date, PgColKind::Date),
        Type::DATE_ARRAY => (DataType::Array, PgColKind::DateArray),
        Type::TIME => (DataType::Time, PgColKind::Time),
        Type::TIMETZ => (DataType::Str, PgColKind::Timetz),
        Type::TIME_ARRAY => (DataType::Array, PgColKind::TimeArray),
        Type::TIMETZ_ARRAY => (DataType::Array, PgColKind::TimetzArray),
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

/// Concrete zero-copy row view over a `tokio-postgres` row.
///
/// JSON/JSONB cells borrow raw UTF-8 JSON bytes straight from the wire buffer as
/// [`ValueRef::Json`] with zero allocation or parsing. Complex array/bit columns decode lazily
/// per-column on first access via [`OnceLock`], avoiding wasted work for unread columns.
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
}

/// Zero-copy probe checking SQL NULL without decoding wire payload bytes.
struct NullProbe;

impl<'a> FromSql<'a> for NullProbe {
    fn from_sql(
        _ty: &Type,
        _raw: &'a [u8],
    ) -> std::result::Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self)
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

/// Binary decoder for PostgreSQL `TIMETZ` (8-byte BE microseconds + 4-byte BE zone offset)
/// preserving the timezone offset and supporting `24:00:00`.
struct RawPgTimeTz(String);

impl<'a> FromSql<'a> for RawPgTimeTz {
    #[expect(
        clippy::big_endian_bytes,
        reason = "PostgreSQL binary wire protocol encodes TIMETZ in big-endian byte order"
    )]
    fn from_sql(
        _ty: &Type,
        raw: &'a [u8],
    ) -> std::result::Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        use std::fmt::Write;
        if raw.len() != 12 {
            return Err(format!("invalid TIMETZ payload length {}", raw.len()).into());
        }
        let micros_bytes: [u8; 8] = raw.get(..8).ok_or("invalid TIMETZ payload")?.try_into()?;
        let offset_bytes: [u8; 4] = raw.get(8..12).ok_or("invalid TIMETZ payload")?.try_into()?;
        let micros = i64::from_be_bytes(micros_bytes);
        let offset_west_secs = i32::from_be_bytes(offset_bytes);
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
        Ok(Self(out))
    }

    fn accepts(ty: &Type) -> bool {
        *ty == Type::TIMETZ
    }
}

/// Zero-copy raw UTF-8 JSON/JSONB decoder borrowing directly from the PostgreSQL wire buffer.
struct RawPgJson<'a>(&'a str);

impl<'a> FromSql<'a> for RawPgJson<'a> {
    fn from_sql(
        ty: &Type,
        raw: &'a [u8],
    ) -> std::result::Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        let bytes = if *ty == Type::JSONB {
            let (version, rest) = raw.split_first().ok_or("empty JSONB payload")?;
            if *version != 1 {
                return Err(format!("unsupported JSONB version {version}").into());
            }
            rest
        } else {
            raw
        };
        Ok(Self(std::str::from_utf8(bytes)?))
    }

    fn accepts(ty: &Type) -> bool {
        matches!(*ty, Type::JSON | Type::JSONB)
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
            PgColKind::Json => Ok(decode_opt::<RawPgJson<'_>>(&self.row, index)?
                .map_or(ValueRef::Null, |json| ValueRef::Json(json.0))),
            PgColKind::Bit
            | PgColKind::InternalChar
            | PgColKind::InternalCharArray
            | PgColKind::Timetz
            | PgColKind::BitArray
            | PgColKind::BoolArray
            | PgColKind::Int2Array
            | PgColKind::Int4Array
            | PgColKind::Int8Array
            | PgColKind::Float4Array
            | PgColKind::Float8Array
            | PgColKind::TextArray
            | PgColKind::NumericArray
            | PgColKind::JsonArray
            | PgColKind::ByteaArray
            | PgColKind::DateArray
            | PgColKind::TimeArray
            | PgColKind::TimetzArray
            | PgColKind::TimestampArray
            | PgColKind::TimestamptzArray
            | PgColKind::OidArray
            | PgColKind::UuidArray => self.get_or_decode_extra(index, kind),
            PgColKind::Bool => {
                Ok(decode_opt::<bool>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Bool))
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
            PgColKind::Float4 => {
                Ok(decode_opt::<f32>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::F32))
            }
            PgColKind::Float8 => {
                Ok(decode_opt::<f64>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::F64))
            }
            PgColKind::Text => {
                Ok(decode_opt::<&str>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Str))
            }
            PgColKind::Numeric => Ok(decode_opt::<rust_decimal::Decimal>(&self.row, index)?
                .map_or(ValueRef::Null, ValueRef::Decimal)),
            PgColKind::Bytea => {
                Ok(decode_opt::<&[u8]>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Bytes))
            }
            PgColKind::Date => {
                Ok(decode_opt::<Date>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Date))
            }
            PgColKind::Time => {
                Ok(decode_opt::<Time>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Time))
            }
            PgColKind::Timestamp => Ok(decode_opt::<DateTime>(&self.row, index)?
                .map_or(ValueRef::Null, ValueRef::DateTime)),
            PgColKind::Timestamptz => match decode_opt::<jiff::Timestamp>(&self.row, index)? {
                Some(ts) => Ok(ValueRef::DateTime(
                    ts.to_zoned_datetime(TimeZone::UTC).datetime(),
                )),
                None => Ok(ValueRef::Null),
            },
            PgColKind::Oid => {
                Ok(decode_opt::<u32>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::U32))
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
        if self.kind_at(index)? == PgColKind::Void {
            return Ok(true);
        }
        Ok(decode_opt::<NullProbe>(&self.row, index)?.is_none())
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
            PgColKind::Oid => Ok(decode_opt::<u32>(&self.row, index)?.map(i64::from)),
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
            PgColKind::Json => Ok(decode_opt::<RawPgJson<'_>>(&self.row, index)?.map(|j| j.0)),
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

/// Streaming query result for the `tokio-postgres` driver holding at most one active `Row`.
pub struct PostgresQueryResult<'c> {
    schema: Arc<ResultSchema>,
    decoders: Arc<[PgColKind]>,
    has_extras: bool,
    stream: Option<Pin<Box<RowStream>>>,
    active: Option<PgRowView>,
    _borrow: PhantomData<&'c mut ()>,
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

    fn set_active_row(&mut self, row: PgRow) {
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

        match std::task::ready!(stream.as_mut().poll_next(cx)) {
            Some(Ok(row)) => {
                this.set_active_row(row);
                Poll::Ready(Ok(true))
            }
            Some(Err(err)) => {
                this.active = None;
                this.stream = None;
                Poll::Ready(Err(crate::driver::map_pg_error(err)))
            }
            None => {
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

impl TypedQueryResult for PostgresQueryResult<'_> {
    type Row<'r>
        = PgRowView
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&PgRowView> {
        self.active.as_ref()
    }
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
            decode_opt::<RawPgTimeTz>(row, idx)?.map_or(Value::Null, |t| Value::String(t.0))
        }
        PgColKind::BitArray => {
            decode_array_value(row, idx, |v: BitVec| Value::String(bit_string(&v)))?
        }
        PgColKind::BoolArray => decode_array_value(row, idx, Value::Bool)?,
        PgColKind::Int2Array => decode_array_value(row, idx, Value::I16)?,
        PgColKind::Int4Array => decode_array_value(row, idx, Value::I32)?,
        PgColKind::Int8Array => decode_array_value(row, idx, Value::I64)?,
        PgColKind::Float4Array => decode_array_value(row, idx, Value::F32)?,
        PgColKind::Float8Array => decode_array_value(row, idx, Value::F64)?,
        PgColKind::TextArray => decode_array_value(row, idx, Value::String)?,
        PgColKind::NumericArray => decode_array_value(row, idx, Value::Decimal)?,
        PgColKind::JsonArray => decode_array_value::<serde_json::Value>(row, idx, Value::from)?,
        PgColKind::ByteaArray => decode_array_value(row, idx, Value::Bytes)?,
        PgColKind::DateArray => decode_array_value(row, idx, Value::Date)?,
        PgColKind::TimeArray => decode_array_value(row, idx, Value::Time)?,
        PgColKind::TimetzArray => {
            decode_array_value(row, idx, |t: RawPgTimeTz| Value::String(t.0))?
        }
        PgColKind::TimestampArray => decode_array_value(row, idx, Value::DateTime)?,
        PgColKind::TimestamptzArray => decode_array_value(row, idx, |ts: jiff::Timestamp| {
            Value::DateTime(ts.to_zoned_datetime(TimeZone::UTC).datetime())
        })?,
        PgColKind::OidArray => decode_array_value(row, idx, Value::U32)?,
        PgColKind::UuidArray => decode_array_value(row, idx, Value::Uuid)?,
        _ => return Ok(None),
    };
    Ok(Some(val))
}

pub(crate) fn decode_opt<'r, T: FromSql<'r>>(
    row: &'r PgRow,
    column_index: usize,
) -> Result<Option<T>> {
    row.try_get::<_, Option<T>>(column_index)
        .map_err(|error| Error::decode(error.to_string()))
}

fn decode_array_value<'r, T: FromSql<'r>>(
    row: &'r PgRow,
    column_index: usize,
    to_value: impl Fn(T) -> Value,
) -> Result<Value> {
    match decode_opt::<Vec<Option<T>>>(row, column_index)? {
        Some(value_array) => {
            let mut values = Vec::with_capacity(value_array.len());
            for value in value_array {
                match value {
                    Some(val) => values.push(to_value(val)),
                    None => values.push(Value::Null),
                }
            }
            Ok(Value::Array(values))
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
            (Type::JSON, DataType::Map, PgColKind::Json, false),
            (Type::JSONB, DataType::Map, PgColKind::Json, false),
            (Type::BYTEA, DataType::Bytes, PgColKind::Bytea, false),
            (Type::DATE, DataType::Date, PgColKind::Date, false),
            (Type::TIME, DataType::Time, PgColKind::Time, false),
            (Type::TIMETZ, DataType::Str, PgColKind::Timetz, true),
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
            (Type::CHAR_ARRAY, PgColKind::InternalCharArray),
            (Type::BPCHAR_ARRAY, PgColKind::TextArray),
            (Type::NAME_ARRAY, PgColKind::TextArray),
            (Type::NUMERIC_ARRAY, PgColKind::NumericArray),
            (Type::JSON_ARRAY, PgColKind::JsonArray),
            (Type::JSONB_ARRAY, PgColKind::JsonArray),
            (Type::BYTEA_ARRAY, PgColKind::ByteaArray),
            (Type::DATE_ARRAY, PgColKind::DateArray),
            (Type::TIME_ARRAY, PgColKind::TimeArray),
            (Type::TIMETZ_ARRAY, PgColKind::TimetzArray),
            (Type::TIMESTAMP_ARRAY, PgColKind::TimestampArray),
            (Type::TIMESTAMPTZ_ARRAY, PgColKind::TimestamptzArray),
            (Type::OID_ARRAY, PgColKind::OidArray),
            (Type::UUID_ARRAY, PgColKind::UuidArray),
        ];

        for (ty, expected_kind) in cases {
            let (dt, kind) = classify_pg_type(&ty);
            assert_eq!(dt, DataType::Array, "type {ty}");
            assert_eq!(kind, expected_kind, "type {ty}");
            assert!(kind.needs_extra_buffer());
        }
    }

    #[test]
    #[expect(
        clippy::big_endian_bytes,
        reason = "PostgreSQL wire protocol transmits 64-bit timestamps in big-endian byte order"
    )]
    fn test_bit_string_and_timestamptz_jiff_decoding() -> Result<()> {
        let mut bits = BitVec::new();
        bits.push(true);
        bits.push(false);
        bits.push(true);
        assert_eq!(bit_string(&bits), "101");

        // Pre-1601 PostgreSQL TIMESTAMPTZ (~500 years before PG epoch 2000-01-01) decodes cleanly
        let year_1500_micros = -15_778_454_400_000_000i64;
        let ts = jiff::Timestamp::from_sql(&Type::TIMESTAMPTZ, &year_1500_micros.to_be_bytes())
            .map_err(|error| Error::decode(error.to_string()))?;
        let dt = ts.to_zoned_datetime(TimeZone::UTC).datetime();
        assert!(dt.year() <= 1501);

        // PostgreSQL 'infinity' / '-infinity' return Err cleanly instead of panicking
        assert!(jiff::Timestamp::from_sql(&Type::TIMESTAMPTZ, &i64::MAX.to_be_bytes()).is_err());
        assert!(jiff::Timestamp::from_sql(&Type::TIMESTAMPTZ, &i64::MIN.to_be_bytes()).is_err());
        Ok(())
    }

    #[test]
    #[expect(
        clippy::big_endian_bytes,
        reason = "PostgreSQL binary wire protocol encodes TIMETZ fields in big-endian byte order"
    )]
    fn test_raw_pg_timetz_and_json_decoders() {
        assert!(RawPgTimeTz::accepts(&Type::TIMETZ));
        assert!(!RawPgTimeTz::accepts(&Type::TIME));
        assert!(RawPgTimeTz::from_sql(&Type::TIMETZ, &[0u8; 4]).is_err());
        let mut bad_micros = Vec::with_capacity(12);
        bad_micros.extend_from_slice(&[0xffu8; 8]);
        bad_micros.extend_from_slice(&[0u8; 4]);
        assert!(RawPgTimeTz::from_sql(&Type::TIMETZ, &bad_micros).is_err());
        let mut noon_plus5 = Vec::with_capacity(12);
        noon_plus5.extend_from_slice(&(12i64 * 3_600 * 1_000_000).to_be_bytes());
        noon_plus5.extend_from_slice(&(-5i32 * 3_600).to_be_bytes());
        assert_eq!(
            RawPgTimeTz::from_sql(&Type::TIMETZ, &noon_plus5)
                .expect("timetz +05:00")
                .0,
            "12:00:00+05:00"
        );
        let mut midnight_24 = Vec::with_capacity(12);
        midnight_24.extend_from_slice(&86_400_000_000i64.to_be_bytes());
        midnight_24.extend_from_slice(&0i32.to_be_bytes());
        assert_eq!(
            RawPgTimeTz::from_sql(&Type::TIMETZ, &midnight_24)
                .expect("timetz 24:00:00")
                .0,
            "24:00:00+00:00"
        );

        assert!(RawPgJson::accepts(&Type::JSON));
        assert!(RawPgJson::accepts(&Type::JSONB));
        assert!(!RawPgJson::accepts(&Type::TEXT));
        assert!(RawPgJson::from_sql(&Type::JSONB, &[]).is_err());
        assert!(RawPgJson::from_sql(&Type::JSONB, &[2u8, b'{', b'}']).is_err());
        let parsed = RawPgJson::from_sql(&Type::JSONB, &[1u8, b'{', b'}']).expect("jsonb");
        assert_eq!(parsed.0, "{}");
        let parsed_json = RawPgJson::from_sql(&Type::JSON, b"{}").expect("json");
        assert_eq!(parsed_json.0, "{}");
    }
}
