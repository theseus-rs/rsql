use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time};
use rsql_driver::{DataType, Error, Result, Value, ValueRef};
use rust_decimal::Decimal;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ColumnKind {
    Boolean,
    TinyInt,
    SmallInt,
    Integer,
    BigInt,
    Float,
    Double,
    Decimal,
    VarChar,
    VarBinary,
    Date,
    Time,
    Timestamp,
    Json,
}

impl ColumnKind {
    pub(crate) fn from_athena_type(raw_type: &str) -> Self {
        let lower = raw_type.trim().to_ascii_lowercase();
        let base = lower.split('(').next().unwrap_or(&lower).trim();
        if lower.contains("with time zone") {
            return Self::VarChar;
        }
        match base {
            "boolean" | "bool" => Self::Boolean,
            "tinyint" => Self::TinyInt,
            "smallint" => Self::SmallInt,
            "integer" | "int" => Self::Integer,
            "bigint" => Self::BigInt,
            "float" | "real" => Self::Float,
            "double" => Self::Double,
            "decimal" => Self::Decimal,
            "varbinary" | "binary" => Self::VarBinary,
            "date" => Self::Date,
            "time" => Self::Time,
            "timestamp" => Self::Timestamp,
            "json" => Self::Json,
            _ => Self::VarChar,
        }
    }

    pub(crate) const fn data_type(self) -> DataType {
        match self {
            Self::Boolean => DataType::Bool,
            Self::TinyInt => DataType::I8,
            Self::SmallInt => DataType::I16,
            Self::Integer => DataType::I32,
            Self::BigInt => DataType::I64,
            Self::Float => DataType::F32,
            Self::Double => DataType::F64,
            Self::Decimal => DataType::Decimal,
            Self::VarBinary => DataType::Bytes,
            Self::Date => DataType::Date,
            Self::Time => DataType::Time,
            Self::Timestamp => DataType::DateTime,
            Self::VarChar | Self::Json => DataType::Str,
        }
    }

    pub(crate) const fn needs_owned_cache(self) -> bool {
        matches!(self, Self::VarBinary)
    }
}

pub(crate) fn decode_value_ref(kind: ColumnKind, text: &str) -> Result<ValueRef<'_>> {
    match kind {
        ColumnKind::Boolean => {
            let parsed = text
                .parse::<bool>()
                .map_err(|error| Error::decode(format!("invalid boolean {text}: {error}")))?;
            Ok(ValueRef::Bool(parsed))
        }
        ColumnKind::TinyInt => {
            let parsed = text
                .parse::<i8>()
                .map_err(|error| Error::decode(format!("invalid tinyint {text}: {error}")))?;
            Ok(ValueRef::I8(parsed))
        }
        ColumnKind::SmallInt => {
            let parsed = text
                .parse::<i16>()
                .map_err(|error| Error::decode(format!("invalid smallint {text}: {error}")))?;
            Ok(ValueRef::I16(parsed))
        }
        ColumnKind::Integer => {
            let parsed = text
                .parse::<i32>()
                .map_err(|error| Error::decode(format!("invalid integer {text}: {error}")))?;
            Ok(ValueRef::I32(parsed))
        }
        ColumnKind::BigInt => {
            let parsed = text
                .parse::<i64>()
                .map_err(|error| Error::decode(format!("invalid bigint {text}: {error}")))?;
            Ok(ValueRef::I64(parsed))
        }
        ColumnKind::Float => {
            let parsed = parse_f32(text)?;
            Ok(ValueRef::F32(parsed))
        }
        ColumnKind::Double => {
            let parsed = parse_f64(text)?;
            Ok(ValueRef::F64(parsed))
        }
        ColumnKind::Decimal => {
            if let Ok(decimal) = Decimal::from_str(text) {
                Ok(ValueRef::Decimal(decimal))
            } else {
                Ok(ValueRef::Str(text))
            }
        }
        ColumnKind::VarChar => Ok(ValueRef::Str(text)),
        ColumnKind::Json => Ok(ValueRef::Json(text)),
        ColumnKind::Date => Ok(ValueRef::Date(Date::from_str(text)?)),
        ColumnKind::Time => Ok(ValueRef::Time(Time::from_str(text)?)),
        ColumnKind::Timestamp => {
            if let Ok(ts) = Timestamp::from_str(text) {
                return Ok(ValueRef::Timestamp(ts));
            }
            let normalized = text.replacen(' ', "T", 1);
            if let Ok(dt) = DateTime::from_str(&normalized) {
                return Ok(ValueRef::DateTime(dt));
            }
            Ok(ValueRef::Str(text))
        }
        ColumnKind::VarBinary => Err(Error::decode(
            "binary Athena cell must be decoded via owned cache".to_string(),
        )),
    }
}

pub(crate) fn decode_owned(kind: ColumnKind, text: &str) -> Result<Value> {
    if kind == ColumnKind::VarBinary {
        let bytes = decode_hex_bytes(text)?;
        return Ok(Value::Bytes(bytes));
    }
    decode_value_ref(kind, text).map(ValueRef::into_owned)
}

fn decode_hex_bytes(text: &str) -> Result<Vec<u8>> {
    let compact: String = text.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let hex = compact.strip_prefix("0x").unwrap_or(&compact);
    if !hex.len().is_multiple_of(2) {
        return Err(Error::decode(format!(
            "invalid Athena hex binary value: {text}"
        )));
    }
    let bytes = hex.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let (pairs, _) = bytes.as_chunks::<2>();
    for &[hi, lo] in pairs {
        let high = hex_val(hi)
            .ok_or_else(|| Error::decode(format!("invalid Athena hex binary value: {text}")))?;
        let low = hex_val(lo)
            .ok_or_else(|| Error::decode(format!("invalid Athena hex binary value: {text}")))?;
        out.push((high << 4) | low);
    }
    Ok(out)
}

const fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn parse_f32(text: &str) -> Result<f32> {
    match text {
        "NaN" => Ok(f32::NAN),
        "Infinity" => Ok(f32::INFINITY),
        "-Infinity" => Ok(f32::NEG_INFINITY),
        _ => text
            .parse::<f32>()
            .map_err(|error| Error::decode(format!("invalid float {text}: {error}"))),
    }
}

fn parse_f64(text: &str) -> Result<f64> {
    match text {
        "NaN" => Ok(f64::NAN),
        "Infinity" => Ok(f64::INFINITY),
        "-Infinity" => Ok(f64::NEG_INFINITY),
        _ => text
            .parse::<f64>()
            .map_err(|error| Error::decode(format!("invalid double {text}: {error}"))),
    }
}

/// Converts [`ValueRef`] parameters to Athena `ExecutionParameters` literal strings.
///
/// # Errors
/// Returns [`rsql_driver::ErrorKind::ConversionError`] if a parameter (such as non-finite `NaN` or
/// `Infinity`) cannot be represented as a constant SQL literal in Athena `ExecutionParameters`.
pub(crate) fn to_execution_parameters(params: &[ValueRef<'_>]) -> Result<Vec<String>> {
    params.iter().map(format_execution_parameter).collect()
}

fn format_execution_parameter(value: &ValueRef<'_>) -> Result<String> {
    match value {
        ValueRef::Null => Ok("NULL".to_string()),
        ValueRef::Bool(b) => Ok(if *b {
            "TRUE".to_string()
        } else {
            "FALSE".to_string()
        }),
        ValueRef::I8(v) => Ok(v.to_string()),
        ValueRef::I16(v) => Ok(v.to_string()),
        ValueRef::I32(v) => Ok(v.to_string()),
        ValueRef::I64(v) => Ok(v.to_string()),
        ValueRef::I128(v) => Ok(v.to_string()),
        ValueRef::U8(v) => Ok(v.to_string()),
        ValueRef::U16(v) => Ok(v.to_string()),
        ValueRef::U32(v) => Ok(v.to_string()),
        ValueRef::U64(v) => Ok(v.to_string()),
        ValueRef::U128(v) => Ok(v.to_string()),
        ValueRef::F32(v) => {
            if !v.is_finite() {
                return Err(Error::conversion(format!(
                    "Athena ExecutionParameters cannot bind non-finite float value: {v}"
                )));
            }
            Ok(v.to_string())
        }
        ValueRef::F64(v) => {
            if !v.is_finite() {
                return Err(Error::conversion(format!(
                    "Athena ExecutionParameters cannot bind non-finite double value: {v}"
                )));
            }
            Ok(v.to_string())
        }
        ValueRef::Decimal(v) => Ok(v.to_string()),
        ValueRef::Str(v) | ValueRef::Json(v) => Ok(format!("'{}'", v.replace('\'', "''"))),
        ValueRef::Bytes(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2 + 3);
            hex.push_str("X'");
            for &byte in *bytes {
                hex.push(hex_nibble(byte >> 4));
                hex.push(hex_nibble(byte & 0x0f));
            }
            hex.push('\'');
            Ok(hex)
        }
        ValueRef::Date(d) => Ok(format!("DATE '{d}'")),
        ValueRef::Time(t) => Ok(format!("TIME '{t}'")),
        ValueRef::DateTime(dt) => {
            let formatted = dt.to_string().replacen('T', " ", 1);
            Ok(format!("TIMESTAMP '{formatted}'"))
        }
        ValueRef::Timestamp(ts) => {
            let utc = jiff::tz::Offset::UTC.to_datetime(*ts);
            let formatted = utc.to_string().replacen('T', " ", 1);
            Ok(format!("TIMESTAMP '{formatted} UTC'"))
        }
        ValueRef::Uuid(u) => Ok(format!("'{u}'")),
        ValueRef::Array(_) | ValueRef::Map(_) => {
            Ok(format!("'{}'", value.to_string().replace('\'', "''")))
        }
    }
}

fn hex_nibble(nibble: u8) -> char {
    if nibble < 10 {
        char::from(b'0' + nibble)
    } else {
        char::from(b'a' + (nibble - 10))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn test_column_kinds_and_data_types() {
        let cases = [
            ("boolean", ColumnKind::Boolean, DataType::Bool),
            ("tinyint", ColumnKind::TinyInt, DataType::I8),
            ("smallint", ColumnKind::SmallInt, DataType::I16),
            ("integer", ColumnKind::Integer, DataType::I32),
            ("bigint", ColumnKind::BigInt, DataType::I64),
            ("float", ColumnKind::Float, DataType::F32),
            ("double", ColumnKind::Double, DataType::F64),
            ("decimal(10, 2)", ColumnKind::Decimal, DataType::Decimal),
            ("varchar", ColumnKind::VarChar, DataType::Str),
            ("varbinary", ColumnKind::VarBinary, DataType::Bytes),
            ("date", ColumnKind::Date, DataType::Date),
            ("time", ColumnKind::Time, DataType::Time),
            ("timestamp", ColumnKind::Timestamp, DataType::DateTime),
            (
                "timestamp with time zone",
                ColumnKind::VarChar,
                DataType::Str,
            ),
            ("json", ColumnKind::Json, DataType::Str),
            ("array", ColumnKind::VarChar, DataType::Str),
        ];
        for (raw, kind, dt) in cases {
            assert_eq!(ColumnKind::from_athena_type(raw), kind);
            assert_eq!(kind.data_type(), dt);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "exercises all Athena scalar, binary, and execution parameter conversions"
    )]
    #[test]
    fn test_decode_and_execution_parameters() -> Result<()> {
        assert_eq!(
            decode_value_ref(ColumnKind::Boolean, "true")?,
            ValueRef::Bool(true)
        );
        assert_eq!(decode_value_ref(ColumnKind::TinyInt, "7")?, ValueRef::I8(7));
        assert_eq!(
            decode_value_ref(ColumnKind::SmallInt, "300")?,
            ValueRef::I16(300)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Integer, "42")?,
            ValueRef::I32(42)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::BigInt, "9000000000")?,
            ValueRef::I64(9_000_000_000)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Float, "1.5")?,
            ValueRef::F32(1.5)
        );
        assert!(matches!(
            decode_value_ref(ColumnKind::Float, "NaN")?,
            ValueRef::F32(v) if v.is_nan()
        ));
        assert_eq!(
            decode_value_ref(ColumnKind::Float, "Infinity")?,
            ValueRef::F32(f32::INFINITY)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Float, "-Infinity")?,
            ValueRef::F32(f32::NEG_INFINITY)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Double, "2.5")?,
            ValueRef::F64(2.5)
        );
        assert!(matches!(
            decode_value_ref(ColumnKind::Double, "NaN")?,
            ValueRef::F64(v) if v.is_nan()
        ));
        assert_eq!(
            decode_value_ref(ColumnKind::Double, "Infinity")?,
            ValueRef::F64(f64::INFINITY)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Double, "-Infinity")?,
            ValueRef::F64(f64::NEG_INFINITY)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Decimal, "12.34")?,
            ValueRef::Decimal(Decimal::new(1234, 2))
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Decimal, "99999999999999999999999999999999999")?,
            ValueRef::Str("99999999999999999999999999999999999")
        );
        assert_eq!(
            decode_value_ref(ColumnKind::VarChar, "hi")?,
            ValueRef::Str("hi")
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Json, "{\"a\":1}")?,
            ValueRef::Json("{\"a\":1}")
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Date, "2026-05-01")?,
            ValueRef::Date(Date::constant(2026, 5, 1))
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Time, "12:30:45")?,
            ValueRef::Time(Time::constant(12, 30, 45, 0))
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Timestamp, "2026-05-01 12:30:45")?,
            ValueRef::DateTime(DateTime::constant(2026, 5, 1, 12, 30, 45, 0))
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Timestamp, "2026-05-01T12:30:45Z")?,
            ValueRef::Timestamp(Timestamp::from_str("2026-05-01T12:30:45Z")?)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Timestamp, "bad-ts")?,
            ValueRef::Str("bad-ts")
        );

        assert_eq!(
            decode_owned(ColumnKind::VarBinary, "de ad be ef")?,
            Value::Bytes(vec![0xde, 0xad, 0xbe, 0xef])
        );
        assert_eq!(
            decode_owned(ColumnKind::VarBinary, "0xCAFE")?,
            Value::Bytes(vec![0xca, 0xfe])
        );
        assert_eq!(decode_owned(ColumnKind::Integer, "9")?, Value::I32(9));

        assert!(decode_value_ref(ColumnKind::Boolean, "nope").is_err());
        assert!(decode_value_ref(ColumnKind::TinyInt, "nope").is_err());
        assert!(decode_value_ref(ColumnKind::SmallInt, "nope").is_err());
        assert!(decode_value_ref(ColumnKind::Integer, "nope").is_err());
        assert!(decode_value_ref(ColumnKind::BigInt, "nope").is_err());
        assert!(decode_value_ref(ColumnKind::Float, "nope").is_err());
        assert!(decode_value_ref(ColumnKind::Double, "nope").is_err());
        assert!(decode_value_ref(ColumnKind::VarBinary, "dead").is_err());
        assert!(decode_owned(ColumnKind::VarBinary, "abc").is_err());
        assert!(decode_owned(ColumnKind::VarBinary, "zz").is_err());
        assert!(decode_owned(ColumnKind::VarBinary, "0z").is_err());
        assert_eq!(
            decode_owned(ColumnKind::VarBinary, "09")?,
            Value::Bytes(vec![9])
        );

        let arr = [Value::I32(1)];
        let params = to_execution_parameters(&[
            ValueRef::Null,
            ValueRef::Bool(true),
            ValueRef::Bool(false),
            ValueRef::I8(1),
            ValueRef::I16(2),
            ValueRef::I32(3),
            ValueRef::I64(4),
            ValueRef::I128(5),
            ValueRef::U8(6),
            ValueRef::U16(7),
            ValueRef::U32(8),
            ValueRef::U64(9),
            ValueRef::U128(10),
            ValueRef::F32(1.5),
            ValueRef::F64(2.5),
            ValueRef::Decimal(Decimal::new(123, 2)),
            ValueRef::Str("a'b"),
            ValueRef::Bytes(&[0xde, 0xad, 0x09]),
            ValueRef::Date(Date::constant(2026, 1, 2)),
            ValueRef::Time(Time::constant(1, 2, 3, 0)),
            ValueRef::DateTime(DateTime::constant(2026, 1, 2, 3, 4, 5, 0)),
            ValueRef::Timestamp(Timestamp::UNIX_EPOCH),
            ValueRef::Uuid(Uuid::nil()),
            ValueRef::Array(&arr),
        ])?;
        assert_eq!(params.first().map(String::as_str), Some("NULL"));
        assert_eq!(params.get(16).map(String::as_str), Some("'a''b'"));
        assert_eq!(params.get(17).map(String::as_str), Some("X'dead09'"));
        assert_eq!(
            params.get(18).map(String::as_str),
            Some("DATE '2026-01-02'")
        );
        assert_eq!(
            params.get(21).map(String::as_str),
            Some("TIMESTAMP '1970-01-01 00:00:00 UTC'")
        );
        assert!(to_execution_parameters(&[ValueRef::F32(f32::NAN)]).is_err());
        assert!(to_execution_parameters(&[ValueRef::F64(f64::INFINITY)]).is_err());
        assert!(to_execution_parameters(&[ValueRef::F64(f64::NEG_INFINITY)]).is_err());
        Ok(())
    }
}
