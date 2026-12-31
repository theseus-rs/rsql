use base64::{Engine, engine::general_purpose::STANDARD};
use indexmap::IndexMap;
use jiff::civil::{Date, DateTime, Time};
use rsql_driver::{DataType, Error, Result, Value, ValueRef};
use rust_decimal::Decimal;
use std::str::FromStr;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ColumnKind {
    Boolean,
    TinyInt,
    SmallInt,
    Integer,
    BigInt,
    Real,
    Double,
    Decimal,
    VarChar,
    VarBinary,
    Date,
    Time,
    Timestamp,
    Uuid,
    Json,
    Array,
    Map,
    Text,
}

impl ColumnKind {
    pub(crate) fn from_trino_type(raw_type: &str) -> Self {
        let lower = raw_type.trim().to_ascii_lowercase();
        let base = lower.split('(').next().unwrap_or(&lower).trim();
        match base {
            "array" => return Self::Array,
            "map" | "row" => return Self::Map,
            _ => {}
        }
        if lower.contains("with time zone") {
            return Self::Text;
        }
        match base {
            "boolean" => Self::Boolean,
            "tinyint" => Self::TinyInt,
            "smallint" => Self::SmallInt,
            "integer" | "int" => Self::Integer,
            "bigint" => Self::BigInt,
            "real" => Self::Real,
            "double" => Self::Double,
            "decimal" => Self::Decimal,
            "varchar" | "char" => Self::VarChar,
            "varbinary" => Self::VarBinary,
            "date" => Self::Date,
            "time" => Self::Time,
            "timestamp" => Self::Timestamp,
            "uuid" => Self::Uuid,
            "json" => Self::Json,
            _ => Self::Text,
        }
    }

    pub(crate) const fn data_type(self) -> DataType {
        match self {
            Self::Boolean => DataType::Bool,
            Self::TinyInt => DataType::I8,
            Self::SmallInt => DataType::I16,
            Self::Integer => DataType::I32,
            Self::BigInt => DataType::I64,
            Self::Real => DataType::F32,
            Self::Double => DataType::F64,
            Self::Decimal => DataType::Decimal,
            Self::VarBinary => DataType::Bytes,
            Self::Date => DataType::Date,
            Self::Time => DataType::Time,
            Self::Timestamp => DataType::DateTime,
            Self::Uuid => DataType::Uuid,
            Self::Array => DataType::Array,
            Self::Map => DataType::Map,
            Self::VarChar | Self::Json | Self::Text => DataType::Str,
        }
    }

    pub(crate) const fn needs_owned_cache(self) -> bool {
        matches!(self, Self::VarBinary | Self::Array | Self::Map | Self::Text)
    }
}

pub(crate) fn json_to_value_ref(
    kind: ColumnKind,
    value: &serde_json::Value,
) -> Result<ValueRef<'_>> {
    if value.is_null() {
        return Ok(ValueRef::Null);
    }

    match kind {
        ColumnKind::Boolean => {
            let parsed = value
                .as_bool()
                .ok_or_else(|| Error::decode(format!("expected boolean value, got {value}")))?;
            Ok(ValueRef::Bool(parsed))
        }
        ColumnKind::TinyInt => Ok(ValueRef::I8(i8::try_from(parse_i64(value)?)?)),
        ColumnKind::SmallInt => Ok(ValueRef::I16(i16::try_from(parse_i64(value)?)?)),
        ColumnKind::Integer => Ok(ValueRef::I32(i32::try_from(parse_i64(value)?)?)),
        ColumnKind::BigInt => Ok(ValueRef::I64(parse_i64(value)?)),
        ColumnKind::Real => {
            let parsed = parse_f64(value)?;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "Trino real is IEEE-754 single precision serialized via JSON number or string"
            )]
            Ok(ValueRef::F32(parsed as f32))
        }
        ColumnKind::Double => Ok(ValueRef::F64(parse_f64(value)?)),
        ColumnKind::Decimal => {
            let text = value
                .as_str()
                .ok_or_else(|| Error::decode(format!("expected decimal string, got {value}")))?;
            if let Ok(decimal) = Decimal::from_str(text) {
                Ok(ValueRef::Decimal(decimal))
            } else {
                Ok(ValueRef::Str(text))
            }
        }
        ColumnKind::VarChar => {
            let text = value
                .as_str()
                .ok_or_else(|| Error::decode(format!("expected string value, got {value}")))?;
            Ok(ValueRef::Str(text))
        }
        ColumnKind::Json => {
            let text = value
                .as_str()
                .ok_or_else(|| Error::decode(format!("expected JSON string, got {value}")))?;
            Ok(ValueRef::Json(text))
        }
        ColumnKind::Date => {
            let text = value
                .as_str()
                .ok_or_else(|| Error::decode(format!("expected date string, got {value}")))?;
            Ok(ValueRef::Date(Date::from_str(text)?))
        }
        ColumnKind::Time => {
            let text = value
                .as_str()
                .ok_or_else(|| Error::decode(format!("expected time string, got {value}")))?;
            Ok(ValueRef::Time(Time::from_str(text)?))
        }
        ColumnKind::Timestamp => {
            let text = value
                .as_str()
                .ok_or_else(|| Error::decode(format!("expected timestamp string, got {value}")))?;
            let normalized = text.replacen(' ', "T", 1);
            if let Ok(dt) = DateTime::from_str(&normalized) {
                Ok(ValueRef::DateTime(dt))
            } else {
                Ok(ValueRef::Str(text))
            }
        }
        ColumnKind::Uuid => {
            let text = value
                .as_str()
                .ok_or_else(|| Error::decode(format!("expected UUID string, got {value}")))?;
            let parsed = Uuid::parse_str(text).map_err(|error| Error::decode(error.to_string()))?;
            Ok(ValueRef::Uuid(parsed))
        }
        ColumnKind::VarBinary | ColumnKind::Array | ColumnKind::Map | ColumnKind::Text => {
            if let Some(text) = value.as_str()
                && kind == ColumnKind::Text
            {
                return Ok(ValueRef::Str(text));
            }
            Err(Error::decode(
                "complex Trino value must be decoded via owned cache".to_string(),
            ))
        }
    }
}

pub(crate) fn json_to_owned_value(kind: ColumnKind, value: &serde_json::Value) -> Result<Value> {
    if value.is_null() {
        return Ok(Value::Null);
    }

    match kind {
        ColumnKind::VarBinary => {
            let text = value
                .as_str()
                .ok_or_else(|| Error::decode(format!("expected base64 string, got {value}")))?;
            let bytes = STANDARD
                .decode(text)
                .map_err(|error| Error::decode(error.to_string()))?;
            Ok(Value::Bytes(bytes))
        }
        ColumnKind::Array => {
            let items = value
                .as_array()
                .ok_or_else(|| Error::decode(format!("expected JSON array, got {value}")))?;
            Ok(Value::Array(items.iter().map(json_any_to_value).collect()))
        }
        ColumnKind::Map => match value {
            serde_json::Value::Object(entries) => {
                let mut map = IndexMap::with_capacity(entries.len());
                for (key, entry_val) in entries {
                    map.insert(Value::String(key.clone()), json_any_to_value(entry_val));
                }
                Ok(Value::Map(Box::new(map)))
            }
            serde_json::Value::Array(items) => {
                let mut map = IndexMap::with_capacity(items.len());
                for (idx, item) in items.iter().enumerate() {
                    map.insert(Value::String(idx.to_string()), json_any_to_value(item));
                }
                Ok(Value::Map(Box::new(map)))
            }
            other => Ok(Value::String(other.to_string())),
        },
        ColumnKind::Text => match value {
            serde_json::Value::String(text) => Ok(Value::String(text.clone())),
            other => Ok(Value::String(other.to_string())),
        },
        _ => json_to_value_ref(kind, value).map(ValueRef::into_owned),
    }
}

fn json_any_to_value(value: &serde_json::Value) -> Value {
    match value {
        serde_json::Value::Null => Value::Null,
        serde_json::Value::Bool(b) => Value::Bool(*b),
        serde_json::Value::Number(num) => {
            if let Some(i) = num.as_i64() {
                Value::I64(i)
            } else if let Some(u) = num.as_u64() {
                Value::U64(u)
            } else {
                num.as_f64()
                    .map_or_else(|| Value::String(num.to_string()), Value::F64)
            }
        }
        serde_json::Value::String(s) => Value::String(s.clone()),
        serde_json::Value::Array(items) => {
            Value::Array(items.iter().map(json_any_to_value).collect())
        }
        serde_json::Value::Object(entries) => {
            let mut map = IndexMap::with_capacity(entries.len());
            for (k, v) in entries {
                map.insert(Value::String(k.clone()), json_any_to_value(v));
            }
            Value::Map(Box::new(map))
        }
    }
}

fn parse_i64(value: &serde_json::Value) -> Result<i64> {
    if let Some(int) = value.as_i64() {
        Ok(int)
    } else if let Some(text) = value.as_str() {
        text.parse::<i64>()
            .map_err(|error| Error::decode(format!("invalid integer {text}: {error}")))
    } else {
        Err(Error::decode(format!(
            "expected integer value, got {value}"
        )))
    }
}

fn parse_f64(value: &serde_json::Value) -> Result<f64> {
    if let Some(float) = value.as_f64() {
        Ok(float)
    } else if let Some(text) = value.as_str() {
        match text {
            "NaN" => Ok(f64::NAN),
            "Infinity" => Ok(f64::INFINITY),
            "-Infinity" => Ok(f64::NEG_INFINITY),
            _ => text
                .parse::<f64>()
                .map_err(|error| Error::decode(format!("invalid float {text}: {error}"))),
        }
    } else {
        Err(Error::decode(format!("expected float value, got {value}")))
    }
}

/// Formats a [`ValueRef`] as a typed Trino SQL literal for `EXECUTE stmt USING ...`.
#[expect(
    clippy::too_many_lines,
    reason = "covers all ValueRef variants with Trino typed literal formatting"
)]
pub(crate) fn format_sql_literal(value: &ValueRef<'_>) -> Result<String> {
    let literal = match value {
        ValueRef::Null => "NULL".to_string(),
        ValueRef::Bool(b) => {
            if *b {
                "TRUE".to_string()
            } else {
                "FALSE".to_string()
            }
        }
        ValueRef::I8(v) => format!("TINYINT '{v}'"),
        ValueRef::I16(v) => format!("SMALLINT '{v}'"),
        ValueRef::I32(v) => v.to_string(),
        ValueRef::I64(v) => format!("BIGINT '{v}'"),
        ValueRef::I128(v) => {
            let rendered = v.to_string();
            if v.unsigned_abs().to_string().len() > 38 {
                return Err(Error::conversion(format!(
                    "i128 value {rendered} exceeds Trino DECIMAL(38) precision"
                )));
            }
            format!("DECIMAL '{rendered}'")
        }
        ValueRef::U8(v) => v.to_string(),
        ValueRef::U16(v) => v.to_string(),
        ValueRef::U32(v) => format!("BIGINT '{v}'"),
        ValueRef::U64(v) => format!("DECIMAL '{v}'"),
        ValueRef::U128(v) => {
            let rendered = v.to_string();
            if rendered.len() > 38 {
                return Err(Error::conversion(format!(
                    "u128 value {rendered} exceeds Trino DECIMAL(38) precision"
                )));
            }
            format!("DECIMAL '{rendered}'")
        }
        ValueRef::F32(v) => {
            if v.is_nan() {
                "CAST(nan() AS REAL)".to_string()
            } else if v.is_infinite() {
                if v.is_sign_positive() {
                    "CAST(infinity() AS REAL)".to_string()
                } else {
                    "CAST(-infinity() AS REAL)".to_string()
                }
            } else {
                format!("REAL '{v}'")
            }
        }
        ValueRef::F64(v) => {
            if v.is_nan() {
                "nan()".to_string()
            } else if v.is_infinite() {
                if v.is_sign_positive() {
                    "infinity()".to_string()
                } else {
                    "-infinity()".to_string()
                }
            } else {
                format!("DOUBLE '{v}'")
            }
        }
        ValueRef::Decimal(v) => format!("DECIMAL '{v}'"),
        ValueRef::Str(v) => quote_string(v),
        ValueRef::Json(v) => format!("JSON {}", quote_string(v)),
        ValueRef::Bytes(bytes) => {
            let mut hex = String::with_capacity(bytes.len() * 2 + 3);
            hex.push_str("X'");
            for &byte in *bytes {
                hex.push(hex_nibble(byte >> 4));
                hex.push(hex_nibble(byte & 0x0f));
            }
            hex.push('\'');
            hex
        }
        ValueRef::Date(d) => format!("DATE '{d}'"),
        ValueRef::Time(t) => format!("TIME '{t}'"),
        ValueRef::DateTime(dt) => {
            let formatted = dt.to_string().replacen('T', " ", 1);
            format!("TIMESTAMP '{formatted}'")
        }
        ValueRef::Timestamp(ts) => format!("from_iso8601_timestamp('{ts}')"),
        ValueRef::Uuid(u) => format!("UUID '{u}'"),
        ValueRef::Array(items) => {
            let formatted: Vec<String> = items
                .iter()
                .map(|item| format_sql_literal(&item.as_ref()))
                .collect::<Result<_>>()?;
            format!("ARRAY[{}]", formatted.join(", "))
        }
        ValueRef::Map(entries) => {
            let keys: Vec<String> = entries
                .keys()
                .map(|k| format_sql_literal(&k.as_ref()))
                .collect::<Result<_>>()?;
            let vals: Vec<String> = entries
                .values()
                .map(|v| format_sql_literal(&v.as_ref()))
                .collect::<Result<_>>()?;
            format!(
                "MAP(ARRAY[{}], ARRAY[{}])",
                keys.join(", "),
                vals.join(", ")
            )
        }
    };
    Ok(literal)
}

fn hex_nibble(nibble: u8) -> char {
    if nibble < 10 {
        char::from(b'0' + nibble)
    } else {
        char::from(b'a' + (nibble - 10))
    }
}

fn quote_string(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_column_kinds_and_data_types() {
        let cases = [
            ("boolean", ColumnKind::Boolean, DataType::Bool),
            ("tinyint", ColumnKind::TinyInt, DataType::I8),
            ("smallint", ColumnKind::SmallInt, DataType::I16),
            ("integer", ColumnKind::Integer, DataType::I32),
            ("bigint", ColumnKind::BigInt, DataType::I64),
            ("real", ColumnKind::Real, DataType::F32),
            ("double", ColumnKind::Double, DataType::F64),
            ("decimal(10, 2)", ColumnKind::Decimal, DataType::Decimal),
            ("varchar(255)", ColumnKind::VarChar, DataType::Str),
            ("char(4)", ColumnKind::VarChar, DataType::Str),
            ("varbinary", ColumnKind::VarBinary, DataType::Bytes),
            ("date", ColumnKind::Date, DataType::Date),
            ("time(3)", ColumnKind::Time, DataType::Time),
            ("timestamp(3)", ColumnKind::Timestamp, DataType::DateTime),
            (
                "timestamp(3) with time zone",
                ColumnKind::Text,
                DataType::Str,
            ),
            ("uuid", ColumnKind::Uuid, DataType::Uuid),
            ("json", ColumnKind::Json, DataType::Str),
            ("array(varchar)", ColumnKind::Array, DataType::Array),
            (
                "array(timestamp(3) with time zone)",
                ColumnKind::Array,
                DataType::Array,
            ),
            ("map(varchar, integer)", ColumnKind::Map, DataType::Map),
            (
                "row(ts timestamp with time zone)",
                ColumnKind::Map,
                DataType::Map,
            ),
            ("ipaddress", ColumnKind::Text, DataType::Str),
        ];

        for (raw, expected_kind, expected_dt) in cases {
            let kind = ColumnKind::from_trino_type(raw);
            assert_eq!(kind, expected_kind, "type {raw}");
            assert_eq!(kind.data_type(), expected_dt, "data_type {raw}");
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "exercises all Trino scalar and complex JSON type conversions"
    )]
    #[test]
    fn test_json_conversions() -> Result<()> {
        assert_eq!(
            json_to_value_ref(ColumnKind::Text, &json!("hello"))?,
            ValueRef::Str("hello")
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::Integer, &json!(null))?,
            ValueRef::Null
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::Boolean, &json!(true))?,
            ValueRef::Bool(true)
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::TinyInt, &json!(7))?,
            ValueRef::I8(7)
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::SmallInt, &json!(300))?,
            ValueRef::I16(300)
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::Integer, &json!(42))?,
            ValueRef::I32(42)
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::BigInt, &json!("9000000000"))?,
            ValueRef::I64(9_000_000_000)
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::Real, &json!(1.5))?,
            ValueRef::F32(1.5)
        );
        assert!(matches!(
            json_to_value_ref(ColumnKind::Double, &json!("NaN"))?,
            ValueRef::F64(v) if v.is_nan()
        ));
        assert_eq!(
            json_to_value_ref(ColumnKind::Double, &json!("Infinity"))?,
            ValueRef::F64(f64::INFINITY)
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::Double, &json!("-Infinity"))?,
            ValueRef::F64(f64::NEG_INFINITY)
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::Double, &json!("2.5"))?,
            ValueRef::F64(2.5)
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::Decimal, &json!("12.34"))?,
            ValueRef::Decimal(Decimal::new(1234, 2))
        );
        assert_eq!(
            json_to_value_ref(
                ColumnKind::Decimal,
                &json!("99999999999999999999999999999999999")
            )?,
            ValueRef::Str("99999999999999999999999999999999999")
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::VarChar, &json!("hello"))?,
            ValueRef::Str("hello")
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::Json, &json!("{\"a\":1}"))?,
            ValueRef::Json("{\"a\":1}")
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::Date, &json!("2026-05-01"))?,
            ValueRef::Date(Date::constant(2026, 5, 1))
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::Time, &json!("12:30:45.123"))?,
            ValueRef::Time(Time::constant(12, 30, 45, 123_000_000))
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::Timestamp, &json!("2026-05-01 12:30:45"))?,
            ValueRef::DateTime(DateTime::constant(2026, 5, 1, 12, 30, 45, 0))
        );
        assert_eq!(
            json_to_value_ref(ColumnKind::Timestamp, &json!("unparseable-ts"))?,
            ValueRef::Str("unparseable-ts")
        );
        let id = Uuid::nil();
        assert_eq!(
            json_to_value_ref(ColumnKind::Uuid, &json!(id.to_string()))?,
            ValueRef::Uuid(id)
        );
        assert_eq!(
            json_to_owned_value(ColumnKind::VarBinary, &json!("aGVsbG8="))?,
            Value::Bytes(b"hello".to_vec())
        );
        assert_eq!(
            json_to_owned_value(ColumnKind::Array, &json!([1, "a", true, null, 2.5]))?,
            Value::Array(vec![
                Value::I64(1),
                Value::String("a".to_string()),
                Value::Bool(true),
                Value::Null,
                Value::F64(2.5),
            ])
        );
        assert!(matches!(
            json_to_owned_value(ColumnKind::Map, &json!({"k": [1, {"nested": 2}]}))?,
            Value::Map(_)
        ));
        assert!(matches!(
            json_to_owned_value(ColumnKind::Map, &json!([10, "rowval"]))?,
            Value::Map(_)
        ));
        assert_eq!(
            json_to_owned_value(ColumnKind::Map, &json!(42))?,
            Value::String("42".to_string())
        );
        assert_eq!(
            json_to_owned_value(ColumnKind::Text, &json!("10.0.0.1"))?,
            Value::String("10.0.0.1".to_string())
        );
        assert_eq!(
            json_to_owned_value(ColumnKind::Text, &json!(123))?,
            Value::String("123".to_string())
        );
        assert_eq!(
            json_to_owned_value(ColumnKind::Integer, &json!(null))?,
            Value::Null
        );
        assert_eq!(
            json_to_owned_value(ColumnKind::Integer, &json!(5))?,
            Value::I32(5)
        );
        assert!(json_to_value_ref(ColumnKind::Boolean, &json!("yes")).is_err());
        assert!(json_to_value_ref(ColumnKind::Integer, &json!(true)).is_err());
        assert!(json_to_value_ref(ColumnKind::Double, &json!(true)).is_err());
        assert!(json_to_value_ref(ColumnKind::VarBinary, &json!("aGVsbG8=")).is_err());
        assert!(json_to_owned_value(ColumnKind::VarBinary, &json!("not-base64!!!")).is_err());
        assert!(json_to_owned_value(ColumnKind::Array, &json!(123)).is_err());
        Ok(())
    }

    #[test]
    fn test_format_sql_literal_all_variants() -> Result<()> {
        let mut map = IndexMap::new();
        map.insert(Value::String("k".to_string()), Value::I32(1));
        let arr = [Value::I32(1), Value::String("o'brien".to_string())];

        assert_eq!(format_sql_literal(&ValueRef::Null)?, "NULL");
        assert_eq!(format_sql_literal(&ValueRef::Bool(true))?, "TRUE");
        assert_eq!(format_sql_literal(&ValueRef::Bool(false))?, "FALSE");
        assert_eq!(format_sql_literal(&ValueRef::I8(-1))?, "TINYINT '-1'");
        assert_eq!(format_sql_literal(&ValueRef::I16(-2))?, "SMALLINT '-2'");
        assert_eq!(format_sql_literal(&ValueRef::I32(3))?, "3");
        assert_eq!(format_sql_literal(&ValueRef::I64(4))?, "BIGINT '4'");
        assert_eq!(format_sql_literal(&ValueRef::I128(5))?, "DECIMAL '5'");
        assert_eq!(format_sql_literal(&ValueRef::U8(1))?, "1");
        assert_eq!(format_sql_literal(&ValueRef::U16(2))?, "2");
        assert_eq!(format_sql_literal(&ValueRef::U32(3))?, "BIGINT '3'");
        assert_eq!(format_sql_literal(&ValueRef::U64(4))?, "DECIMAL '4'");
        assert_eq!(format_sql_literal(&ValueRef::U128(5))?, "DECIMAL '5'");
        assert!(format_sql_literal(&ValueRef::I128(i128::MAX)).is_err());
        assert!(format_sql_literal(&ValueRef::U128(u128::MAX)).is_err());
        assert_eq!(format_sql_literal(&ValueRef::F32(1.5))?, "REAL '1.5'");
        assert_eq!(
            format_sql_literal(&ValueRef::F32(f32::NAN))?,
            "CAST(nan() AS REAL)"
        );
        assert_eq!(
            format_sql_literal(&ValueRef::F32(f32::INFINITY))?,
            "CAST(infinity() AS REAL)"
        );
        assert_eq!(
            format_sql_literal(&ValueRef::F32(f32::NEG_INFINITY))?,
            "CAST(-infinity() AS REAL)"
        );
        assert_eq!(format_sql_literal(&ValueRef::F64(2.5))?, "DOUBLE '2.5'");
        assert_eq!(format_sql_literal(&ValueRef::F64(f64::NAN))?, "nan()");
        assert_eq!(
            format_sql_literal(&ValueRef::F64(f64::INFINITY))?,
            "infinity()"
        );
        assert_eq!(
            format_sql_literal(&ValueRef::F64(f64::NEG_INFINITY))?,
            "-infinity()"
        );
        assert_eq!(
            format_sql_literal(&ValueRef::Decimal(Decimal::new(123, 2)))?,
            "DECIMAL '1.23'"
        );
        assert_eq!(format_sql_literal(&ValueRef::Str("a'b"))?, "'a''b'");
        assert_eq!(
            format_sql_literal(&ValueRef::Json("{\"a\":1}"))?,
            "JSON '{\"a\":1}'"
        );
        assert_eq!(
            format_sql_literal(&ValueRef::Bytes(&[0xde, 0xad, 0x09]))?,
            "X'dead09'"
        );
        assert_eq!(
            format_sql_literal(&ValueRef::Date(Date::constant(2026, 1, 2)))?,
            "DATE '2026-01-02'"
        );
        assert_eq!(
            format_sql_literal(&ValueRef::Time(Time::constant(1, 2, 3, 0)))?,
            "TIME '01:02:03'"
        );
        assert_eq!(
            format_sql_literal(&ValueRef::DateTime(DateTime::constant(
                2026, 1, 2, 3, 4, 5, 0
            )))?,
            "TIMESTAMP '2026-01-02 03:04:05'"
        );
        assert_eq!(
            format_sql_literal(&ValueRef::Timestamp(jiff::Timestamp::UNIX_EPOCH))?,
            "from_iso8601_timestamp('1970-01-01T00:00:00Z')"
        );
        assert_eq!(
            format_sql_literal(&ValueRef::Uuid(Uuid::nil()))?,
            "UUID '00000000-0000-0000-0000-000000000000'"
        );
        assert_eq!(
            format_sql_literal(&ValueRef::Array(&arr))?,
            "ARRAY[1, 'o''brien']"
        );
        assert_eq!(
            format_sql_literal(&ValueRef::Map(&map))?,
            "MAP(ARRAY['k'], ARRAY[1])"
        );
        Ok(())
    }

    #[test]
    fn test_json_conversion_errors_and_fallbacks() -> Result<()> {
        for kind in [
            ColumnKind::Decimal,
            ColumnKind::VarChar,
            ColumnKind::Json,
            ColumnKind::Date,
            ColumnKind::Time,
            ColumnKind::Timestamp,
            ColumnKind::Uuid,
            ColumnKind::Array,
        ] {
            assert!(json_to_value_ref(kind, &json!(123)).is_err());
        }
        assert!(json_to_value_ref(ColumnKind::Integer, &json!(true)).is_err());
        assert!(json_to_value_ref(ColumnKind::Integer, &json!("not-an-int")).is_err());
        assert!(json_to_value_ref(ColumnKind::Double, &json!(true)).is_err());
        assert!(json_to_value_ref(ColumnKind::Double, &json!("not-a-float")).is_err());
        assert!(json_to_owned_value(ColumnKind::VarBinary, &json!(123)).is_err());
        assert!(json_to_owned_value(ColumnKind::Array, &json!(123)).is_err());

        assert_eq!(
            json_to_owned_value(ColumnKind::Map, &json!(42))?,
            Value::String("42".to_string())
        );
        assert_eq!(
            json_to_owned_value(ColumnKind::Text, &json!(42))?,
            Value::String("42".to_string())
        );
        assert_eq!(json_any_to_value(&json!(u64::MAX)), Value::U64(u64::MAX));
        Ok(())
    }
}
