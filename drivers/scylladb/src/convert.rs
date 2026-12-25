use bigdecimal::BigDecimal;
use bigdecimal::num_bigint::BigInt;
use chrono::{NaiveDate, NaiveDateTime, NaiveTime};
use indexmap::IndexMap;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::Offset;
use jiff::{Span, Timestamp};
use rsql_driver::Error::ConversionError;
use rsql_driver::{ArrayRef, DataType, MapRef, Result, Value, ValueRef};
use rust_decimal::Decimal;
use scylla::frame::response::result::{CollectionType, ColumnType, NativeType};
use scylla::value::{
    Counter, CqlDate, CqlDecimal, CqlDuration, CqlTime, CqlTimestamp, CqlValue, CqlVarint,
};
use std::borrow::Cow;
use std::str::FromStr;

const EPOCH_DATE: Date = Date::constant(1970, 1, 1);
const CQL_DATE_EPOCH_OFFSET: i64 = 1i64 << 31;
const NANOS_PER_DAY: i64 = 86_400_000_000_000;

pub(crate) const fn cql_type_to_data_type(column_type: &ColumnType<'_>) -> DataType {
    match column_type {
        ColumnType::Native(native) => match native {
            NativeType::Ascii | NativeType::Text | NativeType::Inet | NativeType::Duration => {
                DataType::Str
            }
            NativeType::Boolean => DataType::Bool,
            NativeType::Blob => DataType::Bytes,
            NativeType::TinyInt => DataType::I8,
            NativeType::SmallInt => DataType::I16,
            NativeType::Int => DataType::I32,
            NativeType::BigInt | NativeType::Counter => DataType::I64,
            NativeType::Varint => DataType::I128,
            NativeType::Float => DataType::F32,
            NativeType::Double => DataType::F64,
            NativeType::Decimal => DataType::Decimal,
            NativeType::Date => DataType::Date,
            NativeType::Time => DataType::Time,
            NativeType::Timestamp => DataType::DateTime,
            NativeType::Uuid | NativeType::Timeuuid => DataType::Uuid,
            _ => DataType::Unknown,
        },
        ColumnType::Collection { typ, .. } => match typ {
            CollectionType::List(_) | CollectionType::Set(_) => DataType::Array,
            CollectionType::Map(_, _) => DataType::Map,
            _ => DataType::Unknown,
        },
        ColumnType::Vector { .. } | ColumnType::Tuple(_) => DataType::Array,
        ColumnType::UserDefinedType { .. } => DataType::Map,
        _ => DataType::Unknown,
    }
}

pub(crate) fn value_refs_to_cql(
    values: &[ValueRef<'_>],
    column_types: &[&ColumnType<'_>],
) -> Result<Vec<Option<CqlValue>>> {
    if values.len() != column_types.len() {
        return Err(ConversionError(format!(
            "expected {} CQL parameters, received {}",
            column_types.len(),
            values.len()
        )));
    }
    let mut out = Vec::with_capacity(values.len());
    for (value, column_type) in values.iter().zip(column_types) {
        if value.is_null() {
            out.push(None);
        } else {
            out.push(Some(value_ref_to_cql(value, column_type)?));
        }
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) fn values_to_cql(
    values: &[Value],
    column_types: &[&ColumnType<'_>],
) -> Result<Vec<Option<CqlValue>>> {
    let refs: Vec<ValueRef<'_>> = values.iter().map(Value::as_ref).collect();
    value_refs_to_cql(&refs, column_types)
}

#[cfg(test)]
pub(crate) fn value_to_cql(value: &Value, column_type: &ColumnType<'_>) -> Result<CqlValue> {
    value_ref_to_cql(&value.as_ref(), column_type)
}

#[expect(
    clippy::too_many_lines,
    reason = "the match intentionally enumerates every CQL type"
)]
pub(crate) fn value_ref_to_cql(
    value: &ValueRef<'_>,
    column_type: &ColumnType<'_>,
) -> Result<CqlValue> {
    if value.is_null() {
        return Err(ConversionError(
            "NULL is only supported for top-level CQL bind markers and tuple or UDT fields"
                .to_string(),
        ));
    }
    let converted = match column_type {
        ColumnType::Native(native) => match native {
            NativeType::Ascii => CqlValue::Ascii(as_cow_str(value).into_owned()),
            NativeType::Text => CqlValue::Text(as_cow_str(value).into_owned()),
            NativeType::Boolean => CqlValue::Boolean(convert_bool(value)?),
            NativeType::Blob => match value {
                ValueRef::Bytes(bytes) => CqlValue::Blob((*bytes).to_vec()),
                _ => return type_error(value, column_type),
            },
            NativeType::Counter => CqlValue::Counter(Counter(convert_i64(value, "counter")?)),
            NativeType::Decimal => CqlValue::Decimal(convert_decimal(value)?),
            NativeType::Date => CqlValue::Date(convert_date(value)?),
            NativeType::Double => CqlValue::Double(convert_f64(value)?),
            NativeType::Duration => CqlValue::Duration(parse_duration(&as_cow_str(value))?),
            NativeType::Float => CqlValue::Float(convert_f32(value)?),
            NativeType::Int => CqlValue::Int(convert_i32(value)?),
            NativeType::BigInt => CqlValue::BigInt(convert_i64(value, "bigint")?),
            NativeType::Timestamp => CqlValue::Timestamp(convert_timestamp(value)?),
            NativeType::Inet => CqlValue::Inet(
                as_cow_str(value)
                    .parse()
                    .map_err(|error| ConversionError(format!("invalid inet address: {error}")))?,
            ),
            NativeType::SmallInt => CqlValue::SmallInt(convert_i16(value)?),
            NativeType::TinyInt => CqlValue::TinyInt(convert_i8(value)?),
            NativeType::Time => CqlValue::Time(convert_time(value)?),
            NativeType::Timeuuid => {
                let uuid = parse_uuid(value)?;
                CqlValue::Timeuuid(uuid.into())
            }
            NativeType::Uuid => CqlValue::Uuid(parse_uuid(value)?),
            NativeType::Varint => CqlValue::Varint(convert_varint(value)?),
            _ => return type_error(value, column_type),
        },
        ColumnType::Collection { typ, .. } => match typ {
            CollectionType::List(element_type) => {
                CqlValue::List(convert_array(value, element_type, column_type)?)
            }
            CollectionType::Set(element_type) => {
                CqlValue::Set(convert_array(value, element_type, column_type)?)
            }
            CollectionType::Map(key_type, value_type) => {
                let ValueRef::Map(map) = value else {
                    return type_error(value, column_type);
                };
                let mut entries = Vec::with_capacity(map.len());
                for (key, val) in map.as_map() {
                    entries.push((
                        value_ref_to_cql(&key.as_ref(), key_type)?,
                        value_ref_to_cql(&val.as_ref(), value_type)?,
                    ));
                }
                CqlValue::Map(entries)
            }
            _ => return type_error(value, column_type),
        },
        ColumnType::Vector { typ, dimensions } => {
            let values = convert_array(value, typ, column_type)?;
            if values.len() != usize::from(*dimensions) {
                return Err(ConversionError(format!(
                    "CQL vector requires {dimensions} values, received {}",
                    values.len()
                )));
            }
            CqlValue::Vector(values)
        }
        ColumnType::Tuple(types) => {
            let ValueRef::Array(values) = value else {
                return type_error(value, column_type);
            };
            if values.len() != types.len() {
                return Err(ConversionError(format!(
                    "CQL tuple requires {} values, received {}",
                    types.len(),
                    values.len()
                )));
            }
            let mut out = Vec::with_capacity(values.len());
            for (val, typ) in values.iter().zip(types) {
                if val.is_null() {
                    out.push(None);
                } else {
                    out.push(Some(value_ref_to_cql(&val.as_ref(), typ)?));
                }
            }
            CqlValue::Tuple(out)
        }
        ColumnType::UserDefinedType { definition, .. } => {
            let ValueRef::Map(map) = value else {
                return type_error(value, column_type);
            };
            let mut fields = Vec::with_capacity(definition.field_types.len());
            for (field_name, field_type) in &definition.field_types {
                let key = Value::String(field_name.to_string());
                let field_value = match map.get(&key) {
                    None | Some(Value::Null) => None,
                    Some(val) => Some(value_ref_to_cql(&val.as_ref(), field_type)?),
                };
                fields.push((field_name.to_string(), field_value));
            }
            CqlValue::UserDefinedType {
                keyspace: definition.keyspace.to_string(),
                name: definition.name.to_string(),
                fields,
            }
        }
        _ => return type_error(value, column_type),
    };
    Ok(converted)
}

fn convert_array(
    value: &ValueRef<'_>,
    element_type: &ColumnType<'_>,
    parent_type: &ColumnType<'_>,
) -> Result<Vec<CqlValue>> {
    let ValueRef::Array(values) = value else {
        return type_error(value, parent_type);
    };
    let mut out = Vec::with_capacity(values.len());
    for val in values.iter() {
        out.push(value_ref_to_cql(&val.as_ref(), element_type)?);
    }
    Ok(out)
}

fn as_cow_str<'a>(value: &'a ValueRef<'a>) -> Cow<'a, str> {
    match value {
        ValueRef::Str(s) => Cow::Borrowed(s),
        _ => Cow::Owned(value.to_string()),
    }
}

fn convert_bool(value: &ValueRef<'_>) -> Result<bool> {
    match value {
        ValueRef::Bool(v) => Ok(*v),
        ValueRef::Str(s) => s.parse().map_err(|error| {
            ConversionError(format!("cannot convert {value} to CQL boolean: {error}"))
        }),
        _ => Err(ConversionError(format!(
            "cannot convert {value} to CQL boolean"
        ))),
    }
}

fn map_int_err(
    value: &ValueRef<'_>,
    label: &str,
    error: impl std::fmt::Display,
) -> rsql_driver::Error {
    ConversionError(format!("cannot convert {value} to CQL {label}: {error}"))
}

fn convert_i8(value: &ValueRef<'_>) -> Result<i8> {
    match value {
        ValueRef::I8(v) => Ok(*v),
        ValueRef::I16(v) => i8::try_from(*v).map_err(|error| map_int_err(value, "tinyint", error)),
        ValueRef::I32(v) => i8::try_from(*v).map_err(|error| map_int_err(value, "tinyint", error)),
        ValueRef::I64(v) => i8::try_from(*v).map_err(|error| map_int_err(value, "tinyint", error)),
        ValueRef::I128(v) => i8::try_from(*v).map_err(|error| map_int_err(value, "tinyint", error)),
        ValueRef::U8(v) => i8::try_from(*v).map_err(|error| map_int_err(value, "tinyint", error)),
        ValueRef::U16(v) => i8::try_from(*v).map_err(|error| map_int_err(value, "tinyint", error)),
        ValueRef::U32(v) => i8::try_from(*v).map_err(|error| map_int_err(value, "tinyint", error)),
        ValueRef::U64(v) => i8::try_from(*v).map_err(|error| map_int_err(value, "tinyint", error)),
        ValueRef::U128(v) => i8::try_from(*v).map_err(|error| map_int_err(value, "tinyint", error)),
        ValueRef::Str(s) => s
            .parse()
            .map_err(|error| map_int_err(value, "tinyint", error)),
        _ => Err(ConversionError(format!(
            "cannot convert {value} to CQL tinyint"
        ))),
    }
}

fn convert_i16(value: &ValueRef<'_>) -> Result<i16> {
    match value {
        ValueRef::I8(v) => Ok(i16::from(*v)),
        ValueRef::I16(v) => Ok(*v),
        ValueRef::I32(v) => {
            i16::try_from(*v).map_err(|error| map_int_err(value, "smallint", error))
        }
        ValueRef::I64(v) => {
            i16::try_from(*v).map_err(|error| map_int_err(value, "smallint", error))
        }
        ValueRef::I128(v) => {
            i16::try_from(*v).map_err(|error| map_int_err(value, "smallint", error))
        }
        ValueRef::U8(v) => Ok(i16::from(*v)),
        ValueRef::U16(v) => {
            i16::try_from(*v).map_err(|error| map_int_err(value, "smallint", error))
        }
        ValueRef::U32(v) => {
            i16::try_from(*v).map_err(|error| map_int_err(value, "smallint", error))
        }
        ValueRef::U64(v) => {
            i16::try_from(*v).map_err(|error| map_int_err(value, "smallint", error))
        }
        ValueRef::U128(v) => {
            i16::try_from(*v).map_err(|error| map_int_err(value, "smallint", error))
        }
        ValueRef::Str(s) => s
            .parse()
            .map_err(|error| map_int_err(value, "smallint", error)),
        _ => Err(ConversionError(format!(
            "cannot convert {value} to CQL smallint"
        ))),
    }
}

fn convert_i32(value: &ValueRef<'_>) -> Result<i32> {
    match value {
        ValueRef::I8(v) => Ok(i32::from(*v)),
        ValueRef::I16(v) => Ok(i32::from(*v)),
        ValueRef::I32(v) => Ok(*v),
        ValueRef::I64(v) => i32::try_from(*v).map_err(|error| map_int_err(value, "int", error)),
        ValueRef::I128(v) => i32::try_from(*v).map_err(|error| map_int_err(value, "int", error)),
        ValueRef::U8(v) => Ok(i32::from(*v)),
        ValueRef::U16(v) => Ok(i32::from(*v)),
        ValueRef::U32(v) => i32::try_from(*v).map_err(|error| map_int_err(value, "int", error)),
        ValueRef::U64(v) => i32::try_from(*v).map_err(|error| map_int_err(value, "int", error)),
        ValueRef::U128(v) => i32::try_from(*v).map_err(|error| map_int_err(value, "int", error)),
        ValueRef::Str(s) => s.parse().map_err(|error| map_int_err(value, "int", error)),
        _ => Err(ConversionError(format!(
            "cannot convert {value} to CQL int"
        ))),
    }
}

fn convert_i64(value: &ValueRef<'_>, label: &str) -> Result<i64> {
    let map_err = |error: std::num::TryFromIntError| {
        ConversionError(format!("cannot convert {value} to CQL {label}: {error}"))
    };
    match value {
        ValueRef::I8(v) => Ok(i64::from(*v)),
        ValueRef::I16(v) => Ok(i64::from(*v)),
        ValueRef::I32(v) => Ok(i64::from(*v)),
        ValueRef::I64(v) => Ok(*v),
        ValueRef::I128(v) => i64::try_from(*v).map_err(map_err),
        ValueRef::U8(v) => Ok(i64::from(*v)),
        ValueRef::U16(v) => Ok(i64::from(*v)),
        ValueRef::U32(v) => Ok(i64::from(*v)),
        ValueRef::U64(v) => i64::try_from(*v).map_err(map_err),
        ValueRef::U128(v) => i64::try_from(*v).map_err(map_err),
        ValueRef::Str(s) => s.parse().map_err(|error| {
            ConversionError(format!("cannot convert {value} to CQL {label}: {error}"))
        }),
        _ => Err(ConversionError(format!(
            "cannot convert {value} to CQL {label}"
        ))),
    }
}

fn convert_f32(value: &ValueRef<'_>) -> Result<f32> {
    match value {
        ValueRef::F32(v) => Ok(*v),
        #[expect(
            clippy::cast_possible_truncation,
            reason = "explicit narrowing to CQL float column"
        )]
        ValueRef::F64(v) => Ok(*v as f32),
        ValueRef::I8(v) => Ok(f32::from(*v)),
        ValueRef::I16(v) => Ok(f32::from(*v)),
        ValueRef::U8(v) => Ok(f32::from(*v)),
        ValueRef::U16(v) => Ok(f32::from(*v)),
        ValueRef::Str(s) => s.parse().map_err(|error| {
            ConversionError(format!("cannot convert {value} to CQL float: {error}"))
        }),
        _ => as_cow_str(value).parse().map_err(|error| {
            ConversionError(format!("cannot convert {value} to CQL float: {error}"))
        }),
    }
}

fn convert_f64(value: &ValueRef<'_>) -> Result<f64> {
    match value {
        ValueRef::F64(v) => Ok(*v),
        ValueRef::F32(v) => Ok(f64::from(*v)),
        ValueRef::I8(v) => Ok(f64::from(*v)),
        ValueRef::I16(v) => Ok(f64::from(*v)),
        ValueRef::I32(v) => Ok(f64::from(*v)),
        ValueRef::U8(v) => Ok(f64::from(*v)),
        ValueRef::U16(v) => Ok(f64::from(*v)),
        ValueRef::U32(v) => Ok(f64::from(*v)),
        ValueRef::Str(s) => s.parse().map_err(|error| {
            ConversionError(format!("cannot convert {value} to CQL double: {error}"))
        }),
        _ => as_cow_str(value).parse().map_err(|error| {
            ConversionError(format!("cannot convert {value} to CQL double: {error}"))
        }),
    }
}

fn convert_decimal(value: &ValueRef<'_>) -> Result<CqlDecimal> {
    match value {
        ValueRef::Decimal(d) => {
            let scale =
                i32::try_from(d.scale()).map_err(|error| ConversionError(error.to_string()))?;
            Ok(CqlDecimal::from_signed_be_bytes_and_exponent(
                i128_to_signed_be_bytes(d.mantissa()),
                scale,
            ))
        }
        ValueRef::I8(v) => Ok(CqlDecimal::from_signed_be_bytes_and_exponent(
            i128_to_signed_be_bytes(i128::from(*v)),
            0,
        )),
        ValueRef::I16(v) => Ok(CqlDecimal::from_signed_be_bytes_and_exponent(
            i128_to_signed_be_bytes(i128::from(*v)),
            0,
        )),
        ValueRef::I32(v) => Ok(CqlDecimal::from_signed_be_bytes_and_exponent(
            i128_to_signed_be_bytes(i128::from(*v)),
            0,
        )),
        ValueRef::I64(v) => Ok(CqlDecimal::from_signed_be_bytes_and_exponent(
            i128_to_signed_be_bytes(i128::from(*v)),
            0,
        )),
        ValueRef::I128(v) => Ok(CqlDecimal::from_signed_be_bytes_and_exponent(
            i128_to_signed_be_bytes(*v),
            0,
        )),
        _ => {
            let decimal = BigDecimal::from_str(&as_cow_str(value))
                .map_err(|error| ConversionError(error.to_string()))?;
            CqlDecimal::try_from(decimal).map_err(|error| ConversionError(error.to_string()))
        }
    }
}

fn convert_varint(value: &ValueRef<'_>) -> Result<CqlVarint> {
    match value {
        ValueRef::I8(v) => Ok(CqlVarint::from_signed_bytes_be(i128_to_signed_be_bytes(
            i128::from(*v),
        ))),
        ValueRef::I16(v) => Ok(CqlVarint::from_signed_bytes_be(i128_to_signed_be_bytes(
            i128::from(*v),
        ))),
        ValueRef::I32(v) => Ok(CqlVarint::from_signed_bytes_be(i128_to_signed_be_bytes(
            i128::from(*v),
        ))),
        ValueRef::I64(v) => Ok(CqlVarint::from_signed_bytes_be(i128_to_signed_be_bytes(
            i128::from(*v),
        ))),
        ValueRef::I128(v) => Ok(CqlVarint::from_signed_bytes_be(i128_to_signed_be_bytes(*v))),
        ValueRef::U8(v) => Ok(CqlVarint::from_signed_bytes_be(i128_to_signed_be_bytes(
            i128::from(*v),
        ))),
        ValueRef::U16(v) => Ok(CqlVarint::from_signed_bytes_be(i128_to_signed_be_bytes(
            i128::from(*v),
        ))),
        ValueRef::U32(v) => Ok(CqlVarint::from_signed_bytes_be(i128_to_signed_be_bytes(
            i128::from(*v),
        ))),
        ValueRef::U64(v) => Ok(CqlVarint::from_signed_bytes_be(i128_to_signed_be_bytes(
            i128::from(*v),
        ))),
        ValueRef::U128(v) => Ok(CqlVarint::from(BigInt::from(*v))),
        _ => {
            let integer = BigInt::from_str(&as_cow_str(value))
                .map_err(|error| ConversionError(error.to_string()))?;
            Ok(CqlVarint::from(integer))
        }
    }
}

fn convert_date(value: &ValueRef<'_>) -> Result<CqlDate> {
    if let ValueRef::Date(date) = value {
        let span = EPOCH_DATE
            .until(*date)
            .map_err(|error| ConversionError(error.to_string()))?;
        let raw = u32::try_from(i64::from(span.get_days()) + CQL_DATE_EPOCH_OFFSET)
            .map_err(|error| ConversionError(error.to_string()))?;
        return Ok(CqlDate(raw));
    }
    let date = NaiveDate::parse_from_str(&as_cow_str(value), "%Y-%m-%d")
        .map_err(|error| ConversionError(error.to_string()))?;
    Ok(CqlDate::from(date))
}

fn convert_time(value: &ValueRef<'_>) -> Result<CqlTime> {
    if let ValueRef::Time(time) = value {
        let nanos = i64::from(time.hour()) * 3_600_000_000_000
            + i64::from(time.minute()) * 60_000_000_000
            + i64::from(time.second()) * 1_000_000_000
            + i64::from(time.subsec_nanosecond());
        return Ok(CqlTime(nanos));
    }
    let time = NaiveTime::parse_from_str(&as_cow_str(value), "%H:%M:%S%.f")
        .map_err(|error| ConversionError(error.to_string()))?;
    CqlTime::try_from(time).map_err(|error| ConversionError(error.to_string()))
}

fn convert_timestamp(value: &ValueRef<'_>) -> Result<CqlTimestamp> {
    if let ValueRef::DateTime(dt) = value {
        let ts = Offset::UTC
            .to_timestamp(*dt)
            .map_err(|error| ConversionError(error.to_string()))?;
        return Ok(CqlTimestamp(ts.as_millisecond()));
    }
    let datetime = parse_datetime(&as_cow_str(value))?;
    Ok(CqlTimestamp::from(datetime.and_utc()))
}

fn parse_uuid(value: &ValueRef<'_>) -> Result<uuid::Uuid> {
    match value {
        ValueRef::Uuid(value) => Ok(*value),
        _ => uuid::Uuid::parse_str(&as_cow_str(value))
            .map_err(|error| ConversionError(error.to_string())),
    }
}

fn parse_datetime(value: &str) -> Result<NaiveDateTime> {
    ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())
        .ok_or_else(|| ConversionError(format!("invalid CQL timestamp: {value}")))
}

fn parse_duration(value: &str) -> Result<CqlDuration> {
    let mut parts = value.split(',').map(str::trim);
    let months = parse_duration_part(parts.next(), "months")?;
    let days = parse_duration_part(parts.next(), "days")?;
    let nanoseconds = parse_duration_part(parts.next(), "nanoseconds")?;
    if parts.next().is_some() {
        return Err(ConversionError(format!("invalid CQL duration: {value}")));
    }
    Ok(CqlDuration {
        months,
        days,
        nanoseconds,
    })
}

fn parse_duration_part<T>(part: Option<&str>, name: &str) -> Result<T>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    let part = part.ok_or_else(|| {
        ConversionError("CQL duration must use months=<n>, days=<n>, nanoseconds=<n>".to_string())
    })?;
    let (actual_name, value) = part
        .split_once('=')
        .ok_or_else(|| ConversionError(format!("invalid CQL duration component: {part}")))?;
    if actual_name != name {
        return Err(ConversionError(format!(
            "expected CQL duration component {name}, found {actual_name}"
        )));
    }
    value
        .parse()
        .map_err(|error| ConversionError(format!("invalid CQL duration {name}: {error}")))
}

fn type_error<T>(value: &ValueRef<'_>, column_type: &ColumnType<'_>) -> Result<T> {
    Err(ConversionError(format!(
        "cannot convert {value:?} to CQL type {}",
        type_name(column_type)
    )))
}

#[expect(
    clippy::big_endian_bytes,
    reason = "CQL varint and decimal binary encoding uses big-endian two's complement"
)]
fn i128_to_signed_be_bytes(value: i128) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let pad = if value < 0 { 0xff } else { 0x00 };
    let mut start = 0usize;
    while start + 1 < bytes.len() {
        let cur = bytes.get(start).copied().unwrap_or(pad);
        let next = bytes.get(start + 1).copied().unwrap_or(0);
        if cur == pad && ((next & 0x80) != 0) == (value < 0) {
            start += 1;
        } else {
            break;
        }
    }
    bytes.get(start..).unwrap_or(&bytes).to_vec()
}

#[expect(
    clippy::big_endian_bytes,
    reason = "CQL varint and decimal binary encoding uses big-endian two's complement"
)]
fn signed_be_bytes_to_i128(bytes: &[u8]) -> Option<i128> {
    let Some(&first) = bytes.first() else {
        return Some(0);
    };
    let negative = (first & 0x80) != 0;
    let pad = if negative { 0xff } else { 0x00 };

    let mut slice = bytes;
    while slice.len() > 16 {
        let cur = *slice.first()?;
        let next = *slice.get(1)?;
        if cur == pad && ((next & 0x80) != 0) == negative {
            slice = slice.get(1..)?;
        } else {
            return None;
        }
    }

    let mut buf = [pad; 16];
    let offset = 16 - slice.len();
    buf.get_mut(offset..)?.copy_from_slice(slice);
    Some(i128::from_be_bytes(buf))
}

fn cql_date_to_jiff(value: CqlDate) -> Option<Date> {
    let days = i64::from(value.0) - CQL_DATE_EPOCH_OFFSET;
    let span = Span::new().try_days(days).ok()?;
    EPOCH_DATE.checked_add(span).ok()
}

fn cql_time_to_jiff(value: CqlTime) -> Option<Time> {
    if !(0..NANOS_PER_DAY).contains(&value.0) {
        return None;
    }
    let total_secs = value.0.div_euclid(1_000_000_000);
    let nanos = i32::try_from(value.0.rem_euclid(1_000_000_000)).ok()?;
    let hour = i8::try_from(total_secs.div_euclid(3_600)).ok()?;
    let minute = i8::try_from(total_secs.rem_euclid(3_600).div_euclid(60)).ok()?;
    let second = i8::try_from(total_secs.rem_euclid(60)).ok()?;
    Time::new(hour, minute, second, nanos).ok()
}

fn cql_timestamp_to_jiff(value: CqlTimestamp) -> Option<DateTime> {
    let secs = value.0.div_euclid(1_000);
    let millis = value.0.rem_euclid(1_000);
    let nanos = i32::try_from(millis * 1_000_000).ok()?;
    let ts = Timestamp::new(secs, nanos).ok()?;
    Some(Offset::UTC.to_datetime(ts))
}

fn cql_decimal_to_rust_decimal(value: &CqlDecimal) -> Option<Decimal> {
    let (bytes, scale) = value.as_signed_be_bytes_slice_and_exponent();
    let mantissa = signed_be_bytes_to_i128(bytes)?;
    if scale >= 0 {
        let scale_u32 = u32::try_from(scale).ok()?;
        if scale_u32 > 28 {
            return None;
        }
        Decimal::try_from_i128_with_scale(mantissa, scale_u32).ok()
    } else {
        let pow = u32::try_from(scale.checked_neg()?).ok()?;
        let factor = 10i128.checked_pow(pow)?;
        let scaled = mantissa.checked_mul(factor)?;
        Decimal::try_from_i128_with_scale(scaled, 0).ok()
    }
}

/// Computes an owned string fallback ONLY when `value` cannot be represented as a zero-copy
/// `ValueRef` scalar/text/blob/array/map (i.e. `Inet`, `Duration`, or out-of-range
/// temporal/decimal/varint).
pub(crate) fn cql_format_fallback(value: &CqlValue) -> Option<String> {
    match value {
        CqlValue::Inet(addr) => Some(addr.to_string()),
        CqlValue::Duration(d) => Some(format!(
            "months={}, days={}, nanoseconds={}",
            d.months, d.days, d.nanoseconds
        )),
        CqlValue::Date(d) if cql_date_to_jiff(*d).is_none() => Some(d.0.to_string()),
        CqlValue::Time(t) if cql_time_to_jiff(*t).is_none() => Some(t.0.to_string()),
        CqlValue::Timestamp(ts) if cql_timestamp_to_jiff(*ts).is_none() => Some(ts.0.to_string()),
        CqlValue::Decimal(d) if cql_decimal_to_rust_decimal(d).is_none() => {
            Some(BigDecimal::from(d.clone()).to_string())
        }
        CqlValue::Varint(v) if signed_be_bytes_to_i128(v.as_signed_bytes_be_slice()).is_none() => {
            Some(BigInt::from_signed_bytes_be(v.as_signed_bytes_be_slice()).to_string())
        }
        CqlValue::Ascii(_)
        | CqlValue::Text(_)
        | CqlValue::Boolean(_)
        | CqlValue::Blob(_)
        | CqlValue::Counter(_)
        | CqlValue::BigInt(_)
        | CqlValue::Decimal(_)
        | CqlValue::Date(_)
        | CqlValue::Double(_)
        | CqlValue::Empty
        | CqlValue::Float(_)
        | CqlValue::Int(_)
        | CqlValue::Timestamp(_)
        | CqlValue::List(_)
        | CqlValue::Set(_)
        | CqlValue::Vector(_)
        | CqlValue::Map(_)
        | CqlValue::UserDefinedType { .. }
        | CqlValue::SmallInt(_)
        | CqlValue::TinyInt(_)
        | CqlValue::Time(_)
        | CqlValue::Timeuuid(_)
        | CqlValue::Tuple(_)
        | CqlValue::Uuid(_)
        | CqlValue::Varint(_) => None,
        other => Some(format!("{other:?}")),
    }
}

/// Zero-copy borrowed conversion from `&CqlValue` to `ValueRef<'_>` directly from the active
/// `scylla::value::Row`.
pub(crate) fn cql_to_value_ref<'a>(value: &'a CqlValue, fallback: Option<&'a str>) -> ValueRef<'a> {
    match value {
        CqlValue::Ascii(s) | CqlValue::Text(s) => ValueRef::Str(s.as_str()),
        CqlValue::Boolean(v) => ValueRef::Bool(*v),
        CqlValue::Blob(b) => ValueRef::Bytes(b.as_slice()),
        CqlValue::Counter(Counter(v)) | CqlValue::BigInt(v) => ValueRef::I64(*v),
        CqlValue::Decimal(d) => cql_decimal_to_rust_decimal(d).map_or_else(
            || ValueRef::Str(fallback.unwrap_or_default()),
            ValueRef::Decimal,
        ),
        CqlValue::Date(d) => cql_date_to_jiff(*d).map_or_else(
            || ValueRef::Str(fallback.unwrap_or_default()),
            ValueRef::Date,
        ),
        CqlValue::Double(v) => ValueRef::F64(*v),
        CqlValue::Empty => ValueRef::Str(""),
        CqlValue::Float(v) => ValueRef::F32(*v),
        CqlValue::Int(v) => ValueRef::I32(*v),
        CqlValue::Timestamp(ts) => cql_timestamp_to_jiff(*ts).map_or_else(
            || ValueRef::Str(fallback.unwrap_or_default()),
            ValueRef::DateTime,
        ),
        CqlValue::List(values) | CqlValue::Set(values) | CqlValue::Vector(values) => {
            let mut items = Vec::with_capacity(values.len());
            for item in values {
                items.push(cql_ref_to_owned_value(item));
            }
            ValueRef::Array(ArrayRef::Owned(items.into_boxed_slice()))
        }
        CqlValue::Map(values) => {
            let mut map = IndexMap::with_capacity(values.len());
            for (k, v) in values {
                map.insert(cql_ref_to_owned_value(k), cql_ref_to_owned_value(v));
            }
            ValueRef::Map(MapRef::Owned(Box::new(map)))
        }
        CqlValue::UserDefinedType { fields, .. } => {
            let mut map = IndexMap::with_capacity(fields.len());
            for (name, val) in fields {
                map.insert(
                    Value::String(name.clone()),
                    val.as_ref().map_or(Value::Null, cql_ref_to_owned_value),
                );
            }
            ValueRef::Map(MapRef::Owned(Box::new(map)))
        }
        CqlValue::SmallInt(v) => ValueRef::I16(*v),
        CqlValue::TinyInt(v) => ValueRef::I8(*v),
        CqlValue::Time(t) => cql_time_to_jiff(*t).map_or_else(
            || ValueRef::Str(fallback.unwrap_or_default()),
            ValueRef::Time,
        ),
        CqlValue::Timeuuid(v) => ValueRef::Uuid((*v).into()),
        CqlValue::Tuple(values) => {
            let mut items = Vec::with_capacity(values.len());
            for val in values {
                items.push(val.as_ref().map_or(Value::Null, cql_ref_to_owned_value));
            }
            ValueRef::Array(ArrayRef::Owned(items.into_boxed_slice()))
        }
        CqlValue::Uuid(v) => ValueRef::Uuid(*v),
        CqlValue::Varint(v) => signed_be_bytes_to_i128(v.as_signed_bytes_be_slice()).map_or_else(
            || ValueRef::Str(fallback.unwrap_or_default()),
            ValueRef::I128,
        ),
        _ => ValueRef::Str(fallback.unwrap_or_default()),
    }
}

fn cql_ref_to_owned_value(value: &CqlValue) -> Value {
    let fallback = cql_format_fallback(value);
    cql_to_value_ref(value, fallback.as_deref()).into_owned()
}

#[cfg(test)]
#[expect(
    clippy::needless_pass_by_value,
    reason = "test helper matching owned CqlValue test fixtures"
)]
pub(crate) fn cql_to_value(value: CqlValue) -> Value {
    cql_ref_to_owned_value(&value)
}

pub(crate) fn type_name(column_type: &ColumnType<'_>) -> String {
    match column_type {
        ColumnType::Native(native) => match native {
            NativeType::Ascii => "ascii",
            NativeType::Boolean => "boolean",
            NativeType::Blob => "blob",
            NativeType::Counter => "counter",
            NativeType::Date => "date",
            NativeType::Decimal => "decimal",
            NativeType::Double => "double",
            NativeType::Duration => "duration",
            NativeType::Float => "float",
            NativeType::Int => "int",
            NativeType::BigInt => "bigint",
            NativeType::Text => "text",
            NativeType::Timestamp => "timestamp",
            NativeType::Inet => "inet",
            NativeType::SmallInt => "smallint",
            NativeType::TinyInt => "tinyint",
            NativeType::Time => "time",
            NativeType::Timeuuid => "timeuuid",
            NativeType::Uuid => "uuid",
            NativeType::Varint => "varint",
            _ => "unknown",
        }
        .to_string(),
        ColumnType::Collection { frozen, typ } => {
            let inner = match typ {
                CollectionType::List(element) => format!("list<{}>", type_name(element)),
                CollectionType::Map(key, value) => {
                    format!("map<{}, {}>", type_name(key), type_name(value))
                }
                CollectionType::Set(element) => format!("set<{}>", type_name(element)),
                _ => "unknown".to_string(),
            };
            frozen_type(*frozen, inner)
        }
        ColumnType::Vector { typ, dimensions } => {
            format!("vector<{}, {dimensions}>", type_name(typ))
        }
        ColumnType::UserDefinedType { frozen, definition } => frozen_type(
            *frozen,
            format!("{}.{}", definition.keyspace, definition.name),
        ),
        ColumnType::Tuple(types) => format!(
            "tuple<{}>",
            types.iter().map(type_name).collect::<Vec<_>>().join(", ")
        ),
        _ => "unknown".to_string(),
    }
}

fn frozen_type(frozen: bool, inner: String) -> String {
    if frozen {
        format!("frozen<{inner}>")
    } else {
        inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scylla::frame::response::result::{CollectionType, UserDefinedType};
    use std::sync::Arc;

    #[test]
    fn converts_bind_values_and_rejects_bad_counts() -> Result<()> {
        let bigint = ColumnType::Native(NativeType::BigInt);
        let text = ColumnType::Native(NativeType::Text);
        assert_eq!(
            values_to_cql(
                &[Value::Null, Value::String("hello".to_string())],
                &[&bigint, &text]
            )?,
            vec![None, Some(CqlValue::Text("hello".to_string()))]
        );
        assert!(values_to_cql(&[Value::I64(1)], &[&bigint, &text]).is_err());
        assert!(value_to_cql(&Value::Null, &text).is_err());
        assert!(value_to_cql(&Value::String("no".to_string()), &bigint).is_err());
        Ok(())
    }

    #[test]
    fn converts_native_values() -> Result<()> {
        assert_eq!(
            value_to_cql(&Value::I64(42), &ColumnType::Native(NativeType::BigInt))?,
            CqlValue::BigInt(42)
        );
        assert_eq!(
            value_to_cql(&Value::I32(7), &ColumnType::Native(NativeType::Ascii))?,
            CqlValue::Ascii("7".to_string())
        );
        assert_eq!(
            value_to_cql(&Value::Bool(true), &ColumnType::Native(NativeType::Boolean))?,
            CqlValue::Boolean(true)
        );
        assert_eq!(
            value_to_cql(
                &Value::Bytes(vec![1, 2]),
                &ColumnType::Native(NativeType::Blob)
            )?,
            CqlValue::Blob(vec![1, 2])
        );
        assert_eq!(
            value_to_cql(&Value::I64(8), &ColumnType::Native(NativeType::Counter))?,
            CqlValue::Counter(Counter(8))
        );
        assert!(matches!(
            value_to_cql(
                &Value::String("12.50".to_string()),
                &ColumnType::Native(NativeType::Decimal)
            )?,
            CqlValue::Decimal(_)
        ));
        assert_eq!(
            cql_to_value(value_to_cql(
                &Value::Decimal(Decimal::new(-1250, 2)),
                &ColumnType::Native(NativeType::Decimal)
            )?),
            Value::Decimal(Decimal::new(-1250, 2))
        );
        assert!(matches!(
            value_to_cql(
                &Value::String("2024-01-02".to_string()),
                &ColumnType::Native(NativeType::Date)
            )?,
            CqlValue::Date(_)
        ));
        assert_eq!(
            cql_to_value(value_to_cql(
                &Value::Date(Date::constant(2024, 1, 2)),
                &ColumnType::Native(NativeType::Date)
            )?),
            Value::Date(Date::constant(2024, 1, 2))
        );
        assert_eq!(
            value_to_cql(&Value::F64(1.5), &ColumnType::Native(NativeType::Double))?,
            CqlValue::Double(1.5)
        );
        assert_eq!(
            value_to_cql(
                &Value::String("months=1, days=2, nanoseconds=3".to_string()),
                &ColumnType::Native(NativeType::Duration)
            )?,
            CqlValue::Duration(CqlDuration {
                months: 1,
                days: 2,
                nanoseconds: 3,
            })
        );
        assert_eq!(
            value_to_cql(&Value::F32(2.5), &ColumnType::Native(NativeType::Float))?,
            CqlValue::Float(2.5)
        );
        assert_eq!(
            value_to_cql(&Value::I32(9), &ColumnType::Native(NativeType::Int))?,
            CqlValue::Int(9)
        );
        Ok(())
    }

    #[test]
    fn converts_native_temporal_and_identifier_values() -> Result<()> {
        let uuid = uuid::Uuid::from_u128(0x67e5_501c_a4aa_4262_8fb4_62e2_5b24_7b4f);
        assert!(matches!(
            value_to_cql(
                &Value::String("2024-01-02 03:04:05.006".to_string()),
                &ColumnType::Native(NativeType::Timestamp)
            )?,
            CqlValue::Timestamp(_)
        ));
        let dt = DateTime::constant(2024, 1, 2, 3, 4, 5, 6_000_000);
        assert_eq!(
            cql_to_value(value_to_cql(
                &Value::DateTime(dt),
                &ColumnType::Native(NativeType::Timestamp)
            )?),
            Value::DateTime(dt)
        );
        assert!(matches!(
            value_to_cql(
                &Value::String("127.0.0.1".to_string()),
                &ColumnType::Native(NativeType::Inet)
            )?,
            CqlValue::Inet(_)
        ));
        assert_eq!(
            value_to_cql(&Value::I16(10), &ColumnType::Native(NativeType::SmallInt))?,
            CqlValue::SmallInt(10)
        );
        assert_eq!(
            value_to_cql(&Value::I8(11), &ColumnType::Native(NativeType::TinyInt))?,
            CqlValue::TinyInt(11)
        );
        assert!(matches!(
            value_to_cql(
                &Value::String("03:04:05.006".to_string()),
                &ColumnType::Native(NativeType::Time)
            )?,
            CqlValue::Time(_)
        ));
        let time = Time::constant(3, 4, 5, 6_000_000);
        assert_eq!(
            cql_to_value(value_to_cql(
                &Value::Time(time),
                &ColumnType::Native(NativeType::Time)
            )?),
            Value::Time(time)
        );
        assert_eq!(
            value_to_cql(&Value::Uuid(uuid), &ColumnType::Native(NativeType::Uuid))?,
            CqlValue::Uuid(uuid)
        );
        assert_eq!(
            value_to_cql(
                &Value::String(uuid.to_string()),
                &ColumnType::Native(NativeType::Timeuuid)
            )?,
            CqlValue::Timeuuid(uuid.into())
        );
        assert_eq!(
            cql_to_value(value_to_cql(
                &Value::I128(-123_456_789),
                &ColumnType::Native(NativeType::Varint)
            )?),
            Value::I128(-123_456_789)
        );
        Ok(())
    }

    #[test]
    fn converts_compound_values() -> Result<()> {
        let list_type = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::List(Box::new(ColumnType::Native(NativeType::Text))),
        };
        assert_eq!(
            value_to_cql(
                &Value::Array(vec![Value::String("a".to_string())]),
                &list_type
            )?,
            CqlValue::List(vec![CqlValue::Text("a".to_string())])
        );
        let set_type = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::Set(Box::new(ColumnType::Native(NativeType::Int))),
        };
        assert_eq!(
            value_to_cql(&Value::Array(vec![Value::I32(1)]), &set_type)?,
            CqlValue::Set(vec![CqlValue::Int(1)])
        );
        let map_type = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::Map(
                Box::new(ColumnType::Native(NativeType::Text)),
                Box::new(ColumnType::Native(NativeType::Int)),
            ),
        };
        let map_value = Value::map(
            std::iter::once((Value::String("one".to_string()), Value::I32(1))).collect(),
        );
        assert_eq!(
            value_to_cql(&map_value, &map_type)?,
            CqlValue::Map(vec![(CqlValue::Text("one".to_string()), CqlValue::Int(1))])
        );

        let vector_type = ColumnType::Vector {
            typ: Box::new(ColumnType::Native(NativeType::Float)),
            dimensions: 2,
        };
        assert_eq!(
            value_to_cql(
                &Value::Array(vec![Value::F32(1.0), Value::F32(2.0)]),
                &vector_type
            )?,
            CqlValue::Vector(vec![CqlValue::Float(1.0), CqlValue::Float(2.0)])
        );
        let tuple_type = ColumnType::Tuple(vec![
            ColumnType::Native(NativeType::Int),
            ColumnType::Native(NativeType::Text),
        ]);
        assert_eq!(
            value_to_cql(&Value::Array(vec![Value::I32(1), Value::Null]), &tuple_type)?,
            CqlValue::Tuple(vec![Some(CqlValue::Int(1)), None])
        );

        let udt_type = ColumnType::UserDefinedType {
            frozen: true,
            definition: Arc::new(UserDefinedType {
                name: Cow::Borrowed("address"),
                keyspace: Cow::Borrowed("app"),
                field_types: vec![
                    (
                        Cow::Borrowed("street"),
                        ColumnType::Native(NativeType::Text),
                    ),
                    (Cow::Borrowed("zip"), ColumnType::Native(NativeType::Int)),
                ],
            }),
        };
        let udt_value = Value::map(
            std::iter::once((
                Value::String("street".to_string()),
                Value::String("Main".to_string()),
            ))
            .collect(),
        );
        assert_eq!(
            value_to_cql(&udt_value, &udt_type)?,
            CqlValue::UserDefinedType {
                keyspace: "app".to_string(),
                name: "address".to_string(),
                fields: vec![
                    (
                        "street".to_string(),
                        Some(CqlValue::Text("Main".to_string()))
                    ),
                    ("zip".to_string(), None),
                ],
            }
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_values() {
        let native_errors = [
            NativeType::Boolean,
            NativeType::Decimal,
            NativeType::Date,
            NativeType::Double,
            NativeType::Float,
            NativeType::Int,
            NativeType::BigInt,
            NativeType::Timestamp,
            NativeType::Inet,
            NativeType::SmallInt,
            NativeType::TinyInt,
            NativeType::Time,
            NativeType::Timeuuid,
            NativeType::Uuid,
            NativeType::Varint,
        ];
        for native_type in native_errors {
            assert!(
                value_to_cql(
                    &Value::String("not-a-value".to_string()),
                    &ColumnType::Native(native_type)
                )
                .is_err()
            );
        }
        assert!(
            value_to_cql(
                &Value::String("bytes".to_string()),
                &ColumnType::Native(NativeType::Blob)
            )
            .is_err()
        );
        for duration in [
            "months=1, days=2",
            "months=1, days=2, nanoseconds=3, extra=4",
            "month=1, days=2, nanoseconds=3",
            "months, days=2, nanoseconds=3",
            "months=x, days=2, nanoseconds=3",
        ] {
            assert!(parse_duration(duration).is_err());
        }

        let list_type = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::List(Box::new(ColumnType::Native(NativeType::Text))),
        };
        let map_type = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::Map(
                Box::new(ColumnType::Native(NativeType::Text)),
                Box::new(ColumnType::Native(NativeType::Int)),
            ),
        };
        let vector_type = ColumnType::Vector {
            typ: Box::new(ColumnType::Native(NativeType::Int)),
            dimensions: 2,
        };
        let tuple_type = ColumnType::Tuple(vec![ColumnType::Native(NativeType::Int)]);
        assert!(value_to_cql(&Value::I32(1), &list_type).is_err());
        assert!(value_to_cql(&Value::I32(1), &map_type).is_err());
        assert!(value_to_cql(&Value::Array(vec![Value::I32(1)]), &vector_type).is_err());
        assert!(value_to_cql(&Value::I32(1), &tuple_type).is_err());
        assert!(value_to_cql(&Value::Array(Vec::new()), &tuple_type).is_err());

        let udt_type = ColumnType::UserDefinedType {
            frozen: false,
            definition: Arc::new(UserDefinedType {
                name: Cow::Borrowed("u"),
                keyspace: Cow::Borrowed("ks"),
                field_types: vec![(Cow::Borrowed("a"), ColumnType::Native(NativeType::Int))],
            }),
        };
        assert!(value_to_cql(&Value::I32(1), &udt_type).is_err());

        // Non-exhaustive fallback branches for cql_to_value & type_name
        assert_eq!(cql_to_value(CqlValue::SmallInt(1)), Value::I16(1));
        assert_eq!(cql_to_value(CqlValue::TinyInt(2)), Value::I8(2));
        assert!(matches!(
            cql_to_value(CqlValue::Time(CqlTime(0))),
            Value::Time(_)
        ));
        assert_eq!(type_name(&udt_type), "ks.u");
    }

    #[test]
    fn converts_cql_results() -> Result<()> {
        let date = NaiveDate::parse_from_str("2024-01-02", "%Y-%m-%d")
            .map_err(|error| ConversionError(error.to_string()))?;
        let datetime = parse_datetime("2024-01-02T03:04:05.006")?;
        let decimal =
            BigDecimal::from_str("12.50").map_err(|error| ConversionError(error.to_string()))?;
        let cql_decimal =
            CqlDecimal::try_from(decimal).map_err(|error| ConversionError(error.to_string()))?;

        assert_eq!(
            cql_to_value(CqlValue::Ascii("a".to_string())),
            Value::String("a".to_string())
        );
        assert_eq!(cql_to_value(CqlValue::Boolean(true)), Value::Bool(true));
        assert_eq!(
            cql_to_value(CqlValue::Blob(vec![1, 2])),
            Value::Bytes(vec![1, 2])
        );
        assert_eq!(cql_to_value(CqlValue::Counter(Counter(3))), Value::I64(3));
        assert_eq!(
            cql_to_value(CqlValue::Decimal(cql_decimal)),
            Value::Decimal(Decimal::new(1250, 2))
        );
        assert_eq!(
            cql_to_value(CqlValue::Date(CqlDate::from(date))),
            Value::Date(Date::constant(2024, 1, 2))
        );
        assert_eq!(cql_to_value(CqlValue::Double(1.5)), Value::F64(1.5));
        assert_eq!(
            cql_to_value(CqlValue::Duration(CqlDuration {
                months: 1,
                days: 2,
                nanoseconds: 3,
            })),
            Value::String("months=1, days=2, nanoseconds=3".to_string())
        );
        assert_eq!(cql_to_value(CqlValue::Empty), Value::String(String::new()));
        assert_eq!(cql_to_value(CqlValue::Float(2.5)), Value::F32(2.5));
        assert_eq!(cql_to_value(CqlValue::Int(4)), Value::I32(4));
        assert_eq!(
            cql_to_value(CqlValue::Timestamp(CqlTimestamp::from(datetime.and_utc()))),
            Value::DateTime(DateTime::constant(2024, 1, 2, 3, 4, 5, 6_000_000))
        );
        assert_eq!(
            cql_to_value(CqlValue::Inet("127.0.0.1".parse().map_err(|error| {
                ConversionError(format!("invalid IP address: {error}"))
            })?)),
            Value::String("127.0.0.1".to_string())
        );
        assert_eq!(
            cql_to_value(CqlValue::List(vec![CqlValue::Boolean(true)])),
            Value::Array(vec![Value::Bool(true)])
        );
        assert_eq!(
            cql_to_value(CqlValue::Set(vec![CqlValue::Int(5)])),
            Value::Array(vec![Value::I32(5)])
        );
        assert_eq!(
            cql_to_value(CqlValue::Vector(vec![CqlValue::Float(1.0)])),
            Value::Array(vec![Value::F32(1.0)])
        );
        assert_eq!(
            cql_to_value(CqlValue::Map(vec![(
                CqlValue::Text("a".to_string()),
                CqlValue::Int(1)
            )])),
            Value::map(std::iter::once((Value::String("a".to_string()), Value::I32(1))).collect())
        );
        Ok(())
    }

    #[test]
    fn converts_complex_cql_results() -> Result<()> {
        let uuid = uuid::Uuid::from_u128(0x67e5_501c_a4aa_4262_8fb4_62e2_5b24_7b4f);
        let time = NaiveTime::parse_from_str("03:04:05.006", "%H:%M:%S%.f")
            .map_err(|error| ConversionError(error.to_string()))?;
        assert_eq!(cql_to_value(CqlValue::SmallInt(6)), Value::I16(6));
        assert_eq!(cql_to_value(CqlValue::TinyInt(7)), Value::I8(7));
        assert_eq!(
            cql_to_value(CqlValue::Time(
                CqlTime::try_from(time).map_err(|error| ConversionError(error.to_string()))?
            )),
            Value::Time(Time::constant(3, 4, 5, 6_000_000))
        );
        assert_eq!(
            cql_to_value(CqlValue::Timeuuid(uuid.into())),
            Value::Uuid(uuid)
        );
        assert_eq!(cql_to_value(CqlValue::Uuid(uuid)), Value::Uuid(uuid));
        assert_eq!(
            cql_to_value(CqlValue::Tuple(vec![Some(CqlValue::Int(8)), None])),
            Value::Array(vec![Value::I32(8), Value::Null])
        );
        assert_eq!(
            cql_to_value(CqlValue::UserDefinedType {
                keyspace: "app".to_string(),
                name: "address".to_string(),
                fields: vec![("street".to_string(), None)],
            }),
            Value::map(
                std::iter::once((Value::String("street".to_string()), Value::Null)).collect()
            )
        );
        assert_eq!(
            cql_to_value(CqlValue::Varint(CqlVarint::from(BigInt::from(9)))),
            Value::I128(9)
        );
        let large = BigInt::from(i128::MAX) + BigInt::from(1u8);
        assert!(matches!(
            cql_to_value(CqlValue::Varint(CqlVarint::from(large))),
            Value::String(_)
        ));
        assert!(matches!(
            cql_to_value(CqlValue::Date(CqlDate(u32::MAX))),
            Value::String(_)
        ));
        assert!(matches!(
            cql_to_value(CqlValue::Timestamp(CqlTimestamp(i64::MAX))),
            Value::String(_)
        ));
        assert!(matches!(
            cql_to_value(CqlValue::Time(CqlTime(i64::MAX))),
            Value::String(_)
        ));
        Ok(())
    }

    #[test]
    fn renders_cql_types() {
        let native_types = [
            (NativeType::Ascii, "ascii"),
            (NativeType::Boolean, "boolean"),
            (NativeType::Blob, "blob"),
            (NativeType::Counter, "counter"),
            (NativeType::Date, "date"),
            (NativeType::Decimal, "decimal"),
            (NativeType::Double, "double"),
            (NativeType::Duration, "duration"),
            (NativeType::Float, "float"),
            (NativeType::Int, "int"),
            (NativeType::BigInt, "bigint"),
            (NativeType::Text, "text"),
            (NativeType::Timestamp, "timestamp"),
            (NativeType::Inet, "inet"),
            (NativeType::SmallInt, "smallint"),
            (NativeType::TinyInt, "tinyint"),
            (NativeType::Time, "time"),
            (NativeType::Timeuuid, "timeuuid"),
            (NativeType::Uuid, "uuid"),
            (NativeType::Varint, "varint"),
        ];
        for (native_type, name) in native_types {
            assert_eq!(type_name(&ColumnType::Native(native_type)), name);
        }

        let list = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::List(Box::new(ColumnType::Native(NativeType::Text))),
        };
        let map = ColumnType::Collection {
            frozen: true,
            typ: CollectionType::Map(
                Box::new(ColumnType::Native(NativeType::Text)),
                Box::new(ColumnType::Native(NativeType::Int)),
            ),
        };
        let set = ColumnType::Collection {
            frozen: false,
            typ: CollectionType::Set(Box::new(ColumnType::Native(NativeType::Uuid))),
        };
        assert_eq!(type_name(&list), "list<text>");
        assert_eq!(type_name(&map), "frozen<map<text, int>>");
        assert_eq!(type_name(&set), "set<uuid>");
        assert_eq!(
            type_name(&ColumnType::Vector {
                typ: Box::new(ColumnType::Native(NativeType::Float)),
                dimensions: 3,
            }),
            "vector<float, 3>"
        );
        assert_eq!(
            type_name(&ColumnType::Tuple(vec![
                ColumnType::Native(NativeType::Int),
                ColumnType::Native(NativeType::Text),
            ])),
            "tuple<int, text>"
        );
        let udt = ColumnType::UserDefinedType {
            frozen: true,
            definition: Arc::new(UserDefinedType {
                name: Cow::Borrowed("address"),
                keyspace: Cow::Borrowed("app"),
                field_types: Vec::new(),
            }),
        };
        assert_eq!(type_name(&udt), "frozen<app.address>");
        let non_frozen_udt = ColumnType::UserDefinedType {
            frozen: false,
            definition: Arc::new(UserDefinedType {
                name: Cow::Borrowed("address"),
                keyspace: Cow::Borrowed("app"),
                field_types: Vec::new(),
            }),
        };
        assert_eq!(type_name(&non_frozen_udt), "app.address");
    }

    #[test]
    fn test_cql_type_to_data_type_all_variants() {
        let native_cases = [
            (NativeType::Ascii, DataType::Str),
            (NativeType::Text, DataType::Str),
            (NativeType::Inet, DataType::Str),
            (NativeType::Duration, DataType::Str),
            (NativeType::Boolean, DataType::Bool),
            (NativeType::Blob, DataType::Bytes),
            (NativeType::TinyInt, DataType::I8),
            (NativeType::SmallInt, DataType::I16),
            (NativeType::Int, DataType::I32),
            (NativeType::BigInt, DataType::I64),
            (NativeType::Counter, DataType::I64),
            (NativeType::Varint, DataType::I128),
            (NativeType::Float, DataType::F32),
            (NativeType::Double, DataType::F64),
            (NativeType::Decimal, DataType::Decimal),
            (NativeType::Date, DataType::Date),
            (NativeType::Time, DataType::Time),
            (NativeType::Timestamp, DataType::DateTime),
            (NativeType::Uuid, DataType::Uuid),
            (NativeType::Timeuuid, DataType::Uuid),
        ];
        for (native, expected) in native_cases {
            assert_eq!(cql_type_to_data_type(&ColumnType::Native(native)), expected);
        }

        assert_eq!(
            cql_type_to_data_type(&ColumnType::Collection {
                frozen: false,
                typ: CollectionType::List(Box::new(ColumnType::Native(NativeType::Int))),
            }),
            DataType::Array
        );
        assert_eq!(
            cql_type_to_data_type(&ColumnType::Collection {
                frozen: false,
                typ: CollectionType::Set(Box::new(ColumnType::Native(NativeType::Int))),
            }),
            DataType::Array
        );
        assert_eq!(
            cql_type_to_data_type(&ColumnType::Collection {
                frozen: false,
                typ: CollectionType::Map(
                    Box::new(ColumnType::Native(NativeType::Text)),
                    Box::new(ColumnType::Native(NativeType::Int)),
                ),
            }),
            DataType::Map
        );
        assert_eq!(
            cql_type_to_data_type(&ColumnType::Vector {
                typ: Box::new(ColumnType::Native(NativeType::Float)),
                dimensions: 4,
            }),
            DataType::Array
        );
        assert_eq!(
            cql_type_to_data_type(&ColumnType::Tuple(vec![ColumnType::Native(
                NativeType::Int
            )])),
            DataType::Array
        );
        assert_eq!(
            cql_type_to_data_type(&ColumnType::UserDefinedType {
                frozen: false,
                definition: Arc::new(UserDefinedType {
                    name: Cow::Borrowed("u"),
                    keyspace: Cow::Borrowed("ks"),
                    field_types: Vec::new(),
                }),
            }),
            DataType::Map
        );
    }

    #[test]
    fn test_integer_and_bool_conversions_all_variants() -> Result<()> {
        assert!(convert_bool(&ValueRef::Str("true"))?);
        assert!(!convert_bool(&ValueRef::Str("false"))?);
        assert!(convert_bool(&ValueRef::I32(1)).is_err());

        let small_vals: &[ValueRef<'_>] = &[
            ValueRef::I8(5),
            ValueRef::I16(5),
            ValueRef::I32(5),
            ValueRef::I64(5),
            ValueRef::I128(5),
            ValueRef::U8(5),
            ValueRef::U16(5),
            ValueRef::U32(5),
            ValueRef::U64(5),
            ValueRef::U128(5),
            ValueRef::Str("5"),
        ];
        for v in small_vals {
            assert_eq!(convert_i8(v)?, 5);
            assert_eq!(convert_i16(v)?, 5);
            assert_eq!(convert_i32(v)?, 5);
            assert_eq!(convert_i64(v, "bigint")?, 5);
        }

        // Overflow & unsupported variants
        for v in [
            ValueRef::I16(300),
            ValueRef::I32(300),
            ValueRef::I64(300),
            ValueRef::I128(300),
            ValueRef::U8(200),
            ValueRef::U16(300),
            ValueRef::U32(300),
            ValueRef::U64(300),
            ValueRef::U128(300),
            ValueRef::Bool(true),
        ] {
            assert!(convert_i8(&v).is_err());
        }
        for v in [
            ValueRef::I32(40_000),
            ValueRef::I64(40_000),
            ValueRef::I128(40_000),
            ValueRef::U16(40_000),
            ValueRef::U32(40_000),
            ValueRef::U64(40_000),
            ValueRef::U128(40_000),
            ValueRef::Bool(true),
        ] {
            assert!(convert_i16(&v).is_err());
        }
        for v in [
            ValueRef::I64(i64::MAX),
            ValueRef::I128(i128::MAX),
            ValueRef::U32(u32::MAX),
            ValueRef::U64(u64::MAX),
            ValueRef::U128(u128::MAX),
            ValueRef::Bool(true),
        ] {
            assert!(convert_i32(&v).is_err());
        }
        for v in [
            ValueRef::I128(i128::MAX),
            ValueRef::U64(u64::MAX),
            ValueRef::U128(u128::MAX),
            ValueRef::Bool(true),
        ] {
            assert!(convert_i64(&v, "bigint").is_err());
        }
        Ok(())
    }

    #[test]
    fn test_float_decimal_and_varint_conversions() -> Result<()> {
        for v in [
            ValueRef::F32(2.0),
            ValueRef::F64(2.0),
            ValueRef::I8(2),
            ValueRef::I16(2),
            ValueRef::U8(2),
            ValueRef::U16(2),
            ValueRef::Str("2.0"),
            ValueRef::I32(2),
        ] {
            assert!((convert_f32(&v)? - 2.0).abs() < f32::EPSILON);
        }
        assert!(convert_f32(&ValueRef::Bool(true)).is_err());

        for v in [
            ValueRef::F64(3.0),
            ValueRef::F32(3.0),
            ValueRef::I8(3),
            ValueRef::I16(3),
            ValueRef::I32(3),
            ValueRef::U8(3),
            ValueRef::U16(3),
            ValueRef::U32(3),
            ValueRef::Str("3.0"),
            ValueRef::I64(3),
        ] {
            assert!((convert_f64(&v)? - 3.0).abs() < f64::EPSILON);
        }
        assert!(convert_f64(&ValueRef::Bool(true)).is_err());

        for v in [
            ValueRef::I8(-1),
            ValueRef::I16(-2),
            ValueRef::I32(-3),
            ValueRef::I64(-4),
            ValueRef::I128(-5),
            ValueRef::U64(6),
        ] {
            let _ = convert_decimal(&v)?;
        }

        for v in [
            ValueRef::I8(-1),
            ValueRef::I16(-2),
            ValueRef::I32(-3),
            ValueRef::I64(-4),
            ValueRef::I128(-5),
            ValueRef::U8(1),
            ValueRef::U16(2),
            ValueRef::U32(3),
            ValueRef::U64(4),
            ValueRef::U128(5),
            ValueRef::Str("123456789012345678901234567890"),
        ] {
            let _ = convert_varint(&v)?;
        }
        Ok(())
    }

    #[test]
    fn test_binary_decimal_and_compound_edge_cases() -> Result<()> {
        assert_eq!(signed_be_bytes_to_i128(&[]), Some(0));
        assert_eq!(signed_be_bytes_to_i128(&[0x00; 20]), Some(0));
        assert_eq!(signed_be_bytes_to_i128(&[0xff; 20]), Some(-1));
        assert_eq!(signed_be_bytes_to_i128(&[0x7f; 17]), None);
        assert_eq!(
            signed_be_bytes_to_i128(&i128_to_signed_be_bytes(i128::MIN)),
            Some(i128::MIN)
        );
        assert_eq!(
            signed_be_bytes_to_i128(&i128_to_signed_be_bytes(i128::MAX)),
            Some(i128::MAX)
        );

        let neg_exp = CqlDecimal::from_signed_be_bytes_and_exponent(vec![5], -2);
        assert_eq!(
            cql_decimal_to_rust_decimal(&neg_exp),
            Some(Decimal::new(500, 0))
        );

        let huge_scale = CqlDecimal::from_signed_be_bytes_and_exponent(vec![5], 30);
        assert_eq!(cql_decimal_to_rust_decimal(&huge_scale), None);
        assert!(cql_format_fallback(&CqlValue::Decimal(huge_scale.clone())).is_some());
        assert!(matches!(
            cql_to_value(CqlValue::Decimal(huge_scale)),
            Value::String(_)
        ));

        let neg_overflow = CqlDecimal::from_signed_be_bytes_and_exponent(vec![5], -100);
        assert_eq!(cql_decimal_to_rust_decimal(&neg_overflow), None);

        assert_eq!(cql_to_value(CqlValue::BigInt(99)), Value::I64(99));
        assert_eq!(
            cql_to_value(CqlValue::UserDefinedType {
                keyspace: "app".to_string(),
                name: "addr".to_string(),
                fields: vec![("city".to_string(), Some(CqlValue::Text("NYC".to_string())))],
            }),
            Value::map(
                std::iter::once((
                    Value::String("city".to_string()),
                    Value::String("NYC".to_string()),
                ))
                .collect()
            )
        );
        let udt_type = ColumnType::UserDefinedType {
            frozen: false,
            definition: Arc::new(UserDefinedType {
                name: Cow::Borrowed("a"),
                keyspace: Cow::Borrowed("ks"),
                field_types: vec![(Cow::Borrowed("f"), ColumnType::Native(NativeType::Int))],
            }),
        };
        assert!(value_to_cql(&Value::I32(1), &udt_type).is_err());
        let null_udt =
            Value::map(std::iter::once((Value::String("f".to_string()), Value::Null)).collect());
        assert_eq!(
            value_to_cql(&null_udt, &udt_type)?,
            CqlValue::UserDefinedType {
                keyspace: "ks".to_string(),
                name: "a".to_string(),
                fields: vec![("f".to_string(), None)],
            }
        );
        let uuid = uuid::Uuid::nil();
        assert_eq!(
            value_to_cql(
                &Value::Uuid(uuid),
                &ColumnType::Native(NativeType::Timeuuid)
            )?,
            CqlValue::Timeuuid(uuid.into())
        );
        Ok(())
    }
}
