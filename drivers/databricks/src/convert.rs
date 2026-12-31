use base64::{Engine, engine::general_purpose::STANDARD};
use indexmap::IndexMap;
use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use rsql_driver::{DataType, Error, Result, Value, ValueRef};
use rust_decimal::Decimal;
use serde_json::{Value as JsonValue, json};
use std::borrow::Cow;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ColumnKind {
    Boolean,
    Byte,
    Short,
    Int,
    Long,
    Float,
    Double,
    Decimal,
    String,
    Binary,
    Date,
    Timestamp,
    Array,
    Map,
}

impl ColumnKind {
    pub(crate) fn from_databricks_type(raw_type: &str) -> Self {
        let upper = raw_type.trim().to_ascii_uppercase();
        let base = upper.split(['(', '<']).next().unwrap_or(&upper).trim();
        match base {
            "BOOLEAN" | "BOOL" => Self::Boolean,
            "BYTE" | "TINYINT" => Self::Byte,
            "SHORT" | "SMALLINT" => Self::Short,
            "INT" | "INTEGER" => Self::Int,
            "LONG" | "BIGINT" => Self::Long,
            "FLOAT" | "REAL" => Self::Float,
            "DOUBLE" => Self::Double,
            "DECIMAL" | "NUMERIC" => Self::Decimal,
            "BINARY" | "BLOB" => Self::Binary,
            "DATE" => Self::Date,
            "TIMESTAMP" | "TIMESTAMP_NTZ" | "DATETIME" => Self::Timestamp,
            "ARRAY" => Self::Array,
            "MAP" | "STRUCT" => Self::Map,
            _ => Self::String,
        }
    }

    pub(crate) const fn data_type(self) -> DataType {
        match self {
            Self::Boolean => DataType::Bool,
            Self::Byte => DataType::I8,
            Self::Short => DataType::I16,
            Self::Int => DataType::I32,
            Self::Long => DataType::I64,
            Self::Float => DataType::F32,
            Self::Double => DataType::F64,
            Self::Decimal => DataType::Decimal,
            Self::Binary => DataType::Bytes,
            Self::Date => DataType::Date,
            Self::Timestamp => DataType::DateTime,
            Self::Array => DataType::Array,
            Self::Map => DataType::Map,
            Self::String => DataType::Str,
        }
    }

    pub(crate) const fn needs_owned_cache(self) -> bool {
        matches!(self, Self::Binary | Self::Array | Self::Map)
    }
}

pub(crate) fn decode_value_ref(kind: ColumnKind, raw: &JsonValue) -> Result<ValueRef<'_>> {
    if raw.is_null() {
        return Ok(ValueRef::Null);
    }

    match kind {
        ColumnKind::Boolean => {
            if let Some(b) = raw.as_bool() {
                return Ok(ValueRef::Bool(b));
            }
            let text = as_str(raw, "BOOLEAN")?;
            let parsed = text
                .parse::<bool>()
                .map_err(|error| Error::decode(format!("invalid boolean {text}: {error}")))?;
            Ok(ValueRef::Bool(parsed))
        }
        ColumnKind::Byte => Ok(ValueRef::I8(i8::try_from(parse_i64(raw)?)?)),
        ColumnKind::Short => Ok(ValueRef::I16(i16::try_from(parse_i64(raw)?)?)),
        ColumnKind::Int => Ok(ValueRef::I32(i32::try_from(parse_i64(raw)?)?)),
        ColumnKind::Long => Ok(ValueRef::I64(parse_i64(raw)?)),
        ColumnKind::Float =>
        {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "Databricks FLOAT is IEEE-754 single precision serialized via JSON"
            )]
            Ok(ValueRef::F32(parse_f64(raw)? as f32))
        }
        ColumnKind::Double => Ok(ValueRef::F64(parse_f64(raw)?)),
        ColumnKind::Decimal => {
            let text = as_str(raw, "DECIMAL")?;
            if let Ok(decimal) = Decimal::from_str(text) {
                Ok(ValueRef::Decimal(decimal))
            } else {
                Ok(ValueRef::Str(text))
            }
        }
        ColumnKind::String => Ok(ValueRef::Str(as_str(raw, "STRING")?)),
        ColumnKind::Date => {
            let text = as_str(raw, "DATE")?;
            Ok(ValueRef::Date(Date::from_str(text)?))
        }
        ColumnKind::Timestamp => {
            let text = as_str(raw, "TIMESTAMP")?;
            if let Ok(ts) = Timestamp::from_str(text) {
                return Ok(ValueRef::Timestamp(ts));
            }
            let normalized = text.replacen(' ', "T", 1);
            if let Ok(dt) = DateTime::from_str(&normalized) {
                return Ok(ValueRef::DateTime(dt));
            }
            Ok(ValueRef::Str(text))
        }
        ColumnKind::Binary | ColumnKind::Array | ColumnKind::Map => Err(Error::decode(
            "complex Databricks cell must be decoded via owned cache".to_string(),
        )),
    }
}

pub(crate) fn decode_owned(kind: ColumnKind, raw: &JsonValue) -> Result<Value> {
    if raw.is_null() {
        return Ok(Value::Null);
    }

    match kind {
        ColumnKind::Binary => {
            let text = as_str(raw, "BINARY")?;
            let bytes = STANDARD
                .decode(text)
                .map_err(|error| Error::decode(error.to_string()))?;
            Ok(Value::Bytes(bytes))
        }
        ColumnKind::Array => {
            let parsed = parse_json_container(raw)?;
            let items = parsed
                .as_array()
                .ok_or_else(|| Error::decode(format!("expected ARRAY JSON, got {raw}")))?;
            Ok(Value::Array(items.iter().map(json_any_to_value).collect()))
        }
        ColumnKind::Map => {
            let parsed = parse_json_container(raw)?;
            let entries = parsed
                .as_object()
                .ok_or_else(|| Error::decode(format!("expected MAP/STRUCT JSON, got {raw}")))?;
            let mut map = IndexMap::with_capacity(entries.len());
            for (k, v) in entries {
                map.insert(Value::String(k.clone()), json_any_to_value(v));
            }
            Ok(Value::Map(Box::new(map)))
        }
        _ => decode_value_ref(kind, raw).map(ValueRef::into_owned),
    }
}

fn parse_json_container(raw: &JsonValue) -> Result<Cow<'_, JsonValue>> {
    match raw {
        JsonValue::String(text) => {
            let parsed: JsonValue = serde_json::from_str(text).map_err(|error| {
                Error::decode(format!("invalid JSON container {text}: {error}"))
            })?;
            Ok(Cow::Owned(parsed))
        }
        other => Ok(Cow::Borrowed(other)),
    }
}

fn json_any_to_value(value: &JsonValue) -> Value {
    match value {
        JsonValue::Null => Value::Null,
        JsonValue::Bool(b) => Value::Bool(*b),
        JsonValue::Number(num) => {
            if let Some(i) = num.as_i64() {
                Value::I64(i)
            } else if let Some(u) = num.as_u64() {
                Value::U64(u)
            } else {
                num.as_f64()
                    .map_or_else(|| Value::String(num.to_string()), Value::F64)
            }
        }
        JsonValue::String(s) => Value::String(s.clone()),
        JsonValue::Array(items) => Value::Array(items.iter().map(json_any_to_value).collect()),
        JsonValue::Object(entries) => {
            let mut map = IndexMap::with_capacity(entries.len());
            for (k, v) in entries {
                map.insert(Value::String(k.clone()), json_any_to_value(v));
            }
            Value::Map(Box::new(map))
        }
    }
}

fn as_str<'a>(raw: &'a JsonValue, expected: &str) -> Result<&'a str> {
    raw.as_str()
        .ok_or_else(|| Error::decode(format!("expected {expected} string, got {raw}")))
}

fn parse_i64(raw: &JsonValue) -> Result<i64> {
    if let Some(i) = raw.as_i64() {
        Ok(i)
    } else if let Some(text) = raw.as_str() {
        text.parse::<i64>()
            .map_err(|error| Error::decode(format!("invalid integer {text}: {error}")))
    } else {
        Err(Error::decode(format!("expected integer value, got {raw}")))
    }
}

fn parse_f64(raw: &JsonValue) -> Result<f64> {
    if let Some(f) = raw.as_f64() {
        Ok(f)
    } else if let Some(text) = raw.as_str() {
        match text {
            "NaN" => Ok(f64::NAN),
            "Infinity" => Ok(f64::INFINITY),
            "-Infinity" => Ok(f64::NEG_INFINITY),
            _ => text
                .parse::<f64>()
                .map_err(|error| Error::decode(format!("invalid float {text}: {error}"))),
        }
    } else {
        Err(Error::decode(format!("expected float value, got {raw}")))
    }
}

fn scan_nested_block_comment(bytes: &[u8], start: usize) -> usize {
    let len = bytes.len();
    let mut i = start + 2;
    let mut depth = 1usize;
    while i + 1 < len && depth > 0 {
        if bytes.get(i) == Some(&b'/') && bytes.get(i + 1) == Some(&b'*') {
            depth += 1;
            i += 2;
        } else if bytes.get(i) == Some(&b'*') && bytes.get(i + 1) == Some(&b'/') {
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    if depth > 0 { len } else { i }
}

/// Converts positional `?` placeholders outside quotes and comments to Databricks named `:p1, :p2`
/// parameter markers.
pub(crate) fn convert_to_named_placeholders(sql: &str) -> Cow<'_, str> {
    if !sql.contains('?') {
        return Cow::Borrowed(sql);
    }
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + 16);
    let mut i = 0;
    let mut param_idx = 0usize;

    while let Some(&b) = bytes.get(i) {
        // Recognize Databricks/Spark raw string literals `r'...'`, `R'...'`, `r"..."`, `R"..."`
        // where backslashes are literal characters, not escape prefixes.
        let is_raw_string = matches!(b, b'r' | b'R')
            && matches!(bytes.get(i + 1), Some(b'\'' | b'"'))
            && i.checked_sub(1)
                .and_then(|p| bytes.get(p))
                .is_none_or(|&prev| {
                    !(prev.is_ascii_alphanumeric() || prev == b'_' || prev == b'$')
                });
        if is_raw_string {
            let start = i;
            let quote = bytes.get(i + 1).copied().unwrap_or(b'\'');
            i += 2;
            while let Some(&c) = bytes.get(i) {
                if c == quote {
                    if bytes.get(i + 1) == Some(&quote) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(sql.get(start..i).unwrap_or_default());
            continue;
        }
        if b == b'\'' || b == b'"' || b == b'`' {
            let quote = b;
            // Single- and double-quoted non-raw string literals treat `\` as an escape prefix
            // in Databricks SQL; backtick-delimited identifiers use doubled backticks only.
            let allow_backslash = quote == b'\'' || quote == b'"';
            let start = i;
            i += 1;
            while let Some(&c) = bytes.get(i) {
                if allow_backslash && c == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if c == quote {
                    if bytes.get(i + 1) == Some(&quote) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            out.push_str(sql.get(start..i).unwrap_or_default());
            continue;
        }
        if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
            let start = i;
            i += 2;
            while i < len && bytes.get(i) != Some(&b'\n') {
                i += 1;
            }
            out.push_str(sql.get(start..i).unwrap_or_default());
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            let start = i;
            i = scan_nested_block_comment(bytes, start);
            out.push_str(sql.get(start..i).unwrap_or_default());
            continue;
        }
        if b == b'?' {
            param_idx += 1;
            out.push_str(":p");
            out.push_str(&param_idx.to_string());
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while !sql.is_char_boundary(i) {
            i += 1;
        }
        out.push_str(sql.get(start..i).unwrap_or_default());
    }

    Cow::Owned(out)
}

fn format_databricks_f32(v: f32) -> String {
    if v.is_nan() {
        "NaN".to_string()
    } else if v.is_infinite() {
        if v.is_sign_positive() {
            "Infinity".to_string()
        } else {
            "-Infinity".to_string()
        }
    } else {
        v.to_string()
    }
}

fn format_databricks_f64(v: f64) -> String {
    if v.is_nan() {
        "NaN".to_string()
    } else if v.is_infinite() {
        if v.is_sign_positive() {
            "Infinity".to_string()
        } else {
            "-Infinity".to_string()
        }
    } else {
        v.to_string()
    }
}

fn databricks_decimal_type(decimal: Decimal) -> String {
    let scale = decimal.scale();
    let mantissa_digits = decimal.mantissa().unsigned_abs().to_string().len();
    let precision = u32::try_from(mantissa_digits)
        .unwrap_or(38)
        .max(scale)
        .clamp(1, 38);
    format!("DECIMAL({precision},{scale})")
}

/// Converts [`ValueRef`] parameters to Databricks Statement Execution API named `parameters`.
pub(crate) fn to_statement_parameters(params: &[ValueRef<'_>]) -> Result<Vec<JsonValue>> {
    params
        .iter()
        .enumerate()
        .map(|(index, value)| {
            let name = format!("p{}", index + 1);
            let entry = match value {
                ValueRef::Null => json!({ "name": name, "type": "STRING" }),
                ValueRef::Bool(v) => {
                    json!({ "name": name, "value": v.to_string(), "type": "BOOLEAN" })
                }
                ValueRef::I8(v) => {
                    json!({ "name": name, "value": v.to_string(), "type": "TINYINT" })
                }
                ValueRef::I16(v) => {
                    json!({ "name": name, "value": v.to_string(), "type": "SMALLINT" })
                }
                ValueRef::I32(v) => json!({ "name": name, "value": v.to_string(), "type": "INT" }),
                ValueRef::I64(v) => {
                    json!({ "name": name, "value": v.to_string(), "type": "BIGINT" })
                }
                ValueRef::I128(v) => {
                    let rendered = v.to_string();
                    if v.unsigned_abs().to_string().len() > 38 {
                        return Err(Error::conversion(format!(
                            "i128 value {rendered} exceeds Databricks DECIMAL(38,0) precision"
                        )));
                    }
                    json!({ "name": name, "value": rendered, "type": "DECIMAL(38,0)" })
                }
                ValueRef::U8(v) => {
                    json!({ "name": name, "value": v.to_string(), "type": "SMALLINT" })
                }
                ValueRef::U16(v) => json!({ "name": name, "value": v.to_string(), "type": "INT" }),
                ValueRef::U32(v) => {
                    json!({ "name": name, "value": v.to_string(), "type": "BIGINT" })
                }
                ValueRef::U64(v) => {
                    json!({ "name": name, "value": v.to_string(), "type": "DECIMAL(38,0)" })
                }
                ValueRef::U128(v) => {
                    let rendered = v.to_string();
                    if rendered.len() > 38 {
                        return Err(Error::conversion(format!(
                            "u128 value {rendered} exceeds Databricks DECIMAL(38,0) precision"
                        )));
                    }
                    json!({ "name": name, "value": rendered, "type": "DECIMAL(38,0)" })
                }
                ValueRef::F32(v) => {
                    json!({ "name": name, "value": format_databricks_f32(*v), "type": "FLOAT" })
                }
                ValueRef::F64(v) => {
                    json!({ "name": name, "value": format_databricks_f64(*v), "type": "DOUBLE" })
                }
                ValueRef::Decimal(v) => {
                    let dec_type = databricks_decimal_type(*v);
                    json!({ "name": name, "value": v.to_string(), "type": dec_type })
                }
                ValueRef::Str(v) | ValueRef::Json(v) => {
                    json!({ "name": name, "value": v, "type": "STRING" })
                }
                ValueRef::Bytes(bytes) => {
                    json!({ "name": name, "value": STANDARD.encode(bytes), "type": "BINARY" })
                }
                ValueRef::Date(d) => {
                    json!({ "name": name, "value": d.to_string(), "type": "DATE" })
                }
                ValueRef::Time(t) => {
                    json!({ "name": name, "value": t.to_string(), "type": "STRING" })
                }
                ValueRef::DateTime(dt) => {
                    json!({ "name": name, "value": dt.to_string(), "type": "TIMESTAMP_NTZ" })
                }
                ValueRef::Timestamp(ts) => {
                    json!({ "name": name, "value": ts.to_string(), "type": "TIMESTAMP" })
                }
                ValueRef::Uuid(u) => {
                    json!({ "name": name, "value": u.to_string(), "type": "STRING" })
                }
                ValueRef::Array(_) | ValueRef::Map(_) => {
                    json!({ "name": name, "value": value.to_string(), "type": "STRING" })
                }
            };
            Ok(entry)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::Time;
    use uuid::Uuid;

    #[test]
    fn test_column_kinds_and_placeholders() {
        assert_eq!(
            convert_to_named_placeholders("SELECT café, ?"),
            "SELECT café, :p1"
        );
        let cases = [
            ("BOOLEAN", ColumnKind::Boolean, DataType::Bool),
            ("TINYINT", ColumnKind::Byte, DataType::I8),
            ("SMALLINT", ColumnKind::Short, DataType::I16),
            ("INT", ColumnKind::Int, DataType::I32),
            ("LONG", ColumnKind::Long, DataType::I64),
            ("BIGINT", ColumnKind::Long, DataType::I64),
            ("FLOAT", ColumnKind::Float, DataType::F32),
            ("DOUBLE", ColumnKind::Double, DataType::F64),
            ("DECIMAL(10,2)", ColumnKind::Decimal, DataType::Decimal),
            ("STRING", ColumnKind::String, DataType::Str),
            ("VARCHAR", ColumnKind::String, DataType::Str),
            ("BINARY", ColumnKind::Binary, DataType::Bytes),
            ("DATE", ColumnKind::Date, DataType::Date),
            ("TIMESTAMP", ColumnKind::Timestamp, DataType::DateTime),
            ("TIMESTAMP_NTZ", ColumnKind::Timestamp, DataType::DateTime),
            ("ARRAY<STRING>", ColumnKind::Array, DataType::Array),
            ("MAP<STRING,INT>", ColumnKind::Map, DataType::Map),
            ("STRUCT<a:INT>", ColumnKind::Map, DataType::Map),
        ];
        for (raw, kind, dt) in cases {
            assert_eq!(ColumnKind::from_databricks_type(raw), kind);
            assert_eq!(kind.data_type(), dt);
        }

        assert_eq!(convert_to_named_placeholders("SELECT 1"), "SELECT 1");
        assert_eq!(
            convert_to_named_placeholders(
                "SELECT '?' AS q, `col?` FROM t WHERE a = ? AND b = ? -- ?\n/* ? */"
            ),
            "SELECT '?' AS q, `col?` FROM t WHERE a = :p1 AND b = :p2 -- ?\n/* ? */"
        );
        assert_eq!(
            convert_to_named_placeholders("SELECT 'it''s ?' , 'esc\\'?' WHERE x = ?"),
            "SELECT 'it''s ?' , 'esc\\'?' WHERE x = :p1"
        );
    }

    #[expect(
        clippy::too_many_lines,
        reason = "exercises all Databricks scalar and complex type conversions"
    )]
    #[test]
    fn test_decode_all_types_and_params() -> Result<()> {
        assert_eq!(
            decode_value_ref(ColumnKind::Int, &json!(null))?,
            ValueRef::Null
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Boolean, &json!("true"))?,
            ValueRef::Bool(true)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Boolean, &json!(false))?,
            ValueRef::Bool(false)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Byte, &json!("7"))?,
            ValueRef::I8(7)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Short, &json!("300"))?,
            ValueRef::I16(300)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Int, &json!("42"))?,
            ValueRef::I32(42)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Long, &json!(99))?,
            ValueRef::I64(99)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Float, &json!("1.5"))?,
            ValueRef::F32(1.5)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Double, &json!(2.5))?,
            ValueRef::F64(2.5)
        );
        assert!(matches!(
            decode_value_ref(ColumnKind::Double, &json!("NaN"))?,
            ValueRef::F64(v) if v.is_nan()
        ));
        assert_eq!(
            decode_value_ref(ColumnKind::Double, &json!("Infinity"))?,
            ValueRef::F64(f64::INFINITY)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Double, &json!("-Infinity"))?,
            ValueRef::F64(f64::NEG_INFINITY)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Decimal, &json!("12.34"))?,
            ValueRef::Decimal(Decimal::new(1234, 2))
        );
        assert_eq!(
            decode_value_ref(
                ColumnKind::Decimal,
                &json!("99999999999999999999999999999999999")
            )?,
            ValueRef::Str("99999999999999999999999999999999999")
        );
        assert_eq!(
            decode_value_ref(ColumnKind::String, &json!("hi"))?,
            ValueRef::Str("hi")
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Date, &json!("2026-05-01"))?,
            ValueRef::Date(Date::constant(2026, 5, 1))
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Timestamp, &json!("2026-05-01T12:30:45Z"))?,
            ValueRef::Timestamp(Timestamp::from_str("2026-05-01T12:30:45Z")?)
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Timestamp, &json!("2026-05-01 12:30:45"))?,
            ValueRef::DateTime(DateTime::constant(2026, 5, 1, 12, 30, 45, 0))
        );
        assert_eq!(
            decode_value_ref(ColumnKind::Timestamp, &json!("raw-ts"))?,
            ValueRef::Str("raw-ts")
        );

        assert_eq!(decode_owned(ColumnKind::Int, &json!(null))?, Value::Null);
        assert_eq!(decode_owned(ColumnKind::Int, &json!("5"))?, Value::I32(5));
        assert_eq!(
            decode_owned(ColumnKind::Binary, &json!("aGk="))?,
            Value::Bytes(b"hi".to_vec())
        );
        assert_eq!(
            decode_owned(ColumnKind::Array, &json!("[1, \"a\", true, null, 2.5]"))?,
            Value::Array(vec![
                Value::I64(1),
                Value::String("a".to_string()),
                Value::Bool(true),
                Value::Null,
                Value::F64(2.5),
            ])
        );
        assert!(matches!(
            decode_owned(ColumnKind::Map, &json!("{\"k\":{\"nested\":[1]}}"))?,
            Value::Map(_)
        ));
        assert!(matches!(
            decode_owned(ColumnKind::Map, &json!({"k": "v"}))?,
            Value::Map(_)
        ));

        assert!(decode_value_ref(ColumnKind::Boolean, &json!("nope")).is_err());
        assert!(decode_value_ref(ColumnKind::Int, &json!(true)).is_err());
        assert!(decode_value_ref(ColumnKind::Double, &json!(true)).is_err());
        assert!(decode_value_ref(ColumnKind::Binary, &json!("aGk=")).is_err());
        assert!(decode_owned(ColumnKind::Binary, &json!("!!!")).is_err());
        assert!(decode_owned(ColumnKind::Array, &json!("not-json")).is_err());
        assert!(decode_owned(ColumnKind::Array, &json!("{}")).is_err());
        assert!(decode_owned(ColumnKind::Map, &json!("[]")).is_err());

        let mut map = IndexMap::new();
        map.insert(Value::String("k".to_string()), Value::I32(1));
        let arr = [Value::I32(1)];
        let params = to_statement_parameters(&[
            ValueRef::Null,
            ValueRef::Bool(true),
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
            ValueRef::Str("s"),
            ValueRef::Json("{}"),
            ValueRef::Bytes(b"hi"),
            ValueRef::Date(Date::constant(2026, 1, 2)),
            ValueRef::Time(Time::constant(1, 2, 3, 0)),
            ValueRef::DateTime(DateTime::constant(2026, 1, 2, 3, 4, 5, 0)),
            ValueRef::Timestamp(Timestamp::UNIX_EPOCH),
            ValueRef::Uuid(Uuid::nil()),
            ValueRef::Array(&arr),
            ValueRef::Map(&map),
        ])?;
        assert_eq!(params.len(), 25);
        assert_eq!(
            params.first().and_then(|p| p.get("name")),
            Some(&json!("p1"))
        );
        assert_eq!(
            params.get(14).and_then(|p| p.get("type")),
            Some(&json!("DECIMAL(3,2)"))
        );
        assert_eq!(
            params.get(17).and_then(|p| p.get("value")),
            Some(&json!("aGk="))
        );
        // Non-finite floats emit Infinity / -Infinity / NaN and 39-digit i128/u128 return Err
        let special = to_statement_parameters(&[
            ValueRef::F64(f64::INFINITY),
            ValueRef::F64(f64::NEG_INFINITY),
            ValueRef::F32(f32::NAN),
        ])?;
        assert_eq!(special[0].get("value"), Some(&json!("Infinity")));
        assert_eq!(special[1].get("value"), Some(&json!("-Infinity")));
        assert_eq!(special[2].get("value"), Some(&json!("NaN")));
        assert!(to_statement_parameters(&[ValueRef::I128(i128::MAX)]).is_err());
        assert!(to_statement_parameters(&[ValueRef::U128(u128::MAX)]).is_err());
        Ok(())
    }

    #[test]
    fn test_decode_error_and_placeholder_edge_cases() {
        assert_eq!(json_any_to_value(&json!(u64::MAX)), Value::U64(u64::MAX));
        assert!(as_str(&json!(123), "STRING").is_err());
        assert!(parse_i64(&json!(true)).is_err());
        assert!(parse_i64(&json!("not-an-int")).is_err());
        assert!(parse_f64(&json!(true)).is_err());
        assert!(parse_f64(&json!("not-a-float")).is_err());

        assert_eq!(
            convert_to_named_placeholders("SELECT 'it\\'s ?', 'a''b?', ? -- ?\n/* ? */ + ?"),
            "SELECT 'it\\'s ?', 'a''b?', :p1 -- ?\n/* ? */ + :p2"
        );
        // Raw strings and backtick identifiers ending in backslash do not escape closing delimiter
        assert_eq!(
            convert_to_named_placeholders(
                r#"SELECT r'foo\', r"bar\", R'baz?\', R"qux?\", `col\` FROM t WHERE a = ?"#
            ),
            r#"SELECT r'foo\', r"bar\", R'baz?\', R"qux?\", `col\` FROM t WHERE a = :p1"#
        );
        // Backtick identifier with doubled backtick and `?` inside
        assert_eq!(
            convert_to_named_placeholders("SELECT `col``?` FROM t WHERE a = ?"),
            "SELECT `col``?` FROM t WHERE a = :p1"
        );
        // Databricks double-quoted string literals honor `\"` and `\\` backslash escapes
        assert_eq!(
            convert_to_named_placeholders(r#"SELECT "hello \" world" FROM t WHERE id = ?"#),
            r#"SELECT "hello \" world" FROM t WHERE id = :p1"#
        );
        assert_eq!(
            convert_to_named_placeholders(r#"SELECT "say \"hi?\"" FROM t WHERE id = ?"#),
            r#"SELECT "say \"hi?\"" FROM t WHERE id = :p1"#
        );
        assert_eq!(
            convert_to_named_placeholders(r#"SELECT "trail\\" FROM t WHERE id = ?"#),
            r#"SELECT "trail\\" FROM t WHERE id = :p1"#
        );
    }
}
