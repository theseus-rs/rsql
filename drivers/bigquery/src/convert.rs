use base64::{Engine, engine::general_purpose::STANDARD};
use indexmap::IndexMap;
use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time};
use rsql_driver::{DataType, Error, Result, Value, ValueRef};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{Value as JsonValue, json};
use std::str::FromStr;

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct TableFieldSchema {
    pub(crate) name: String,
    #[serde(rename = "type")]
    pub(crate) field_type: String,
    pub(crate) mode: Option<String>,
    #[serde(default)]
    pub(crate) fields: Vec<Self>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ScalarKind {
    Bool,
    Int64,
    Float64,
    Numeric,
    String,
    Bytes,
    Date,
    Time,
    DateTime,
    Timestamp,
    Json,
    Record,
}

impl ScalarKind {
    pub(crate) fn from_bq_type(raw: &str) -> Self {
        match raw.trim().to_ascii_uppercase().as_str() {
            "BOOLEAN" | "BOOL" => Self::Bool,
            "INTEGER" | "INT64" => Self::Int64,
            "FLOAT" | "FLOAT64" => Self::Float64,
            "NUMERIC" | "BIGNUMERIC" => Self::Numeric,
            "BYTES" => Self::Bytes,
            "DATE" => Self::Date,
            "TIME" => Self::Time,
            "DATETIME" => Self::DateTime,
            "TIMESTAMP" => Self::Timestamp,
            "JSON" => Self::Json,
            "RECORD" | "STRUCT" => Self::Record,
            _ => Self::String,
        }
    }

    pub(crate) const fn data_type(self) -> DataType {
        match self {
            Self::Bool => DataType::Bool,
            Self::Int64 => DataType::I64,
            Self::Float64 => DataType::F64,
            Self::Numeric => DataType::Decimal,
            Self::Bytes => DataType::Bytes,
            Self::Date => DataType::Date,
            Self::Time => DataType::Time,
            Self::DateTime | Self::Timestamp => DataType::DateTime,
            Self::Record => DataType::Map,
            Self::String | Self::Json => DataType::Str,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ColumnSpec {
    pub(crate) name: String,
    pub(crate) native_type: String,
    pub(crate) repeated: bool,
    pub(crate) scalar: ScalarKind,
    pub(crate) nullable: Option<bool>,
    pub(crate) nested: Vec<Self>,
}

impl ColumnSpec {
    pub(crate) fn from_field(field: &TableFieldSchema) -> Self {
        let repeated = field
            .mode
            .as_deref()
            .is_some_and(|mode| mode.eq_ignore_ascii_case("REPEATED"));
        let nullable = field
            .mode
            .as_deref()
            .map(|mode| !mode.eq_ignore_ascii_case("REQUIRED"));
        let scalar = ScalarKind::from_bq_type(&field.field_type);
        let nested = field.fields.iter().map(Self::from_field).collect();
        let native_type = if repeated {
            format!("ARRAY<{}>", field.field_type)
        } else {
            field.field_type.clone()
        };
        Self {
            name: field.name.clone(),
            native_type,
            repeated,
            scalar,
            nullable,
            nested,
        }
    }

    pub(crate) const fn data_type(&self) -> DataType {
        if self.repeated {
            DataType::Array
        } else {
            self.scalar.data_type()
        }
    }

    pub(crate) const fn needs_owned_cache(&self) -> bool {
        self.repeated || matches!(self.scalar, ScalarKind::Bytes | ScalarKind::Record)
    }

    pub(crate) fn decode_value_ref<'a>(&self, raw: &'a JsonValue) -> Result<ValueRef<'a>> {
        if raw.is_null() {
            return Ok(ValueRef::Null);
        }
        if self.repeated {
            return Err(Error::decode(
                "complex BigQuery cell must be decoded via owned cache".to_string(),
            ));
        }

        match self.scalar {
            ScalarKind::Bool => {
                if let Some(b) = raw.as_bool() {
                    return Ok(ValueRef::Bool(b));
                }
                let text = as_str(raw, "boolean")?;
                let parsed = text
                    .parse::<bool>()
                    .map_err(|error| Error::decode(format!("invalid boolean {text}: {error}")))?;
                Ok(ValueRef::Bool(parsed))
            }
            ScalarKind::Int64 => {
                if let Some(i) = raw.as_i64() {
                    return Ok(ValueRef::I64(i));
                }
                let text = as_str(raw, "INT64")?;
                let parsed = text
                    .parse::<i64>()
                    .map_err(|error| Error::decode(format!("invalid INT64 {text}: {error}")))?;
                Ok(ValueRef::I64(parsed))
            }
            ScalarKind::Float64 => {
                if let Some(f) = raw.as_f64() {
                    return Ok(ValueRef::F64(f));
                }
                let text = as_str(raw, "FLOAT64")?;
                let parsed = match text {
                    "NaN" => f64::NAN,
                    "Infinity" => f64::INFINITY,
                    "-Infinity" => f64::NEG_INFINITY,
                    _ => text.parse::<f64>().map_err(|error| {
                        Error::decode(format!("invalid FLOAT64 {text}: {error}"))
                    })?,
                };
                Ok(ValueRef::F64(parsed))
            }
            ScalarKind::Numeric => {
                let text = as_str(raw, "NUMERIC")?;
                if let Ok(decimal) = Decimal::from_str(text) {
                    Ok(ValueRef::Decimal(decimal))
                } else {
                    Ok(ValueRef::Str(text))
                }
            }
            ScalarKind::String => Ok(ValueRef::Str(as_str(raw, "STRING")?)),
            ScalarKind::Json => Ok(ValueRef::Json(as_str(raw, "JSON")?)),
            ScalarKind::Date => {
                let text = as_str(raw, "DATE")?;
                Ok(ValueRef::Date(Date::from_str(text)?))
            }
            ScalarKind::Time => {
                let text = as_str(raw, "TIME")?;
                Ok(ValueRef::Time(Time::from_str(text)?))
            }
            ScalarKind::DateTime => {
                let text = as_str(raw, "DATETIME")?;
                let normalized = text.replacen(' ', "T", 1);
                if let Ok(dt) = DateTime::from_str(&normalized) {
                    Ok(ValueRef::DateTime(dt))
                } else {
                    Ok(ValueRef::Str(text))
                }
            }
            ScalarKind::Timestamp => {
                let text = as_str(raw, "TIMESTAMP")?;
                if let Some(ts) = parse_bq_timestamp(text) {
                    Ok(ValueRef::Timestamp(ts))
                } else {
                    Ok(ValueRef::Str(text))
                }
            }
            ScalarKind::Bytes | ScalarKind::Record => Err(Error::decode(
                "complex BigQuery cell must be decoded via owned cache".to_string(),
            )),
        }
    }

    pub(crate) fn decode_owned(&self, raw: &JsonValue) -> Result<Value> {
        if raw.is_null() {
            return Ok(Value::Null);
        }

        if self.repeated {
            let items = raw
                .as_array()
                .ok_or_else(|| Error::decode(format!("expected repeated JSON array, got {raw}")))?;
            let elem_spec = Self {
                repeated: false,
                ..self.clone()
            };
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                let inner = item.get("v").unwrap_or(item);
                values.push(elem_spec.decode_owned(inner)?);
            }
            return Ok(Value::Array(values));
        }

        match self.scalar {
            ScalarKind::Bytes => {
                let text = as_str(raw, "BYTES")?;
                let bytes = STANDARD.decode(text).map_err(Error::decode_from)?;
                Ok(Value::Bytes(bytes))
            }
            ScalarKind::Record => {
                let fields = raw.get("f").and_then(JsonValue::as_array).ok_or_else(|| {
                    Error::decode(format!("expected STRUCT object with 'f', got {raw}"))
                })?;
                let mut map = IndexMap::with_capacity(fields.len());
                for (index, cell) in fields.iter().enumerate() {
                    let inner = cell.get("v").unwrap_or(&JsonValue::Null);
                    if let Some(field_spec) = self.nested.get(index) {
                        let val = field_spec.decode_owned(inner)?;
                        map.insert(Value::String(field_spec.name.clone()), val);
                    } else {
                        let key = index.to_string();
                        let val = match inner {
                            JsonValue::Null => Value::Null,
                            JsonValue::String(s) => Value::String(s.clone()),
                            other => Value::String(other.to_string()),
                        };
                        map.insert(Value::String(key), val);
                    }
                }
                Ok(Value::Map(Box::new(map)))
            }
            _ => self.decode_value_ref(raw).map(ValueRef::into_owned),
        }
    }
}

fn as_str<'a>(value: &'a JsonValue, expected: &str) -> Result<&'a str> {
    value
        .as_str()
        .ok_or_else(|| Error::decode(format!("expected {expected} string, got {value}")))
}

fn parse_bq_timestamp(text: &str) -> Option<Timestamp> {
    if let Ok(ts) = Timestamp::from_str(text) {
        return Some(ts);
    }
    if let Some(stripped) = text.strip_suffix(" UTC") {
        let iso = format!("{}Z", stripped.replacen(' ', "T", 1));
        if let Ok(ts) = Timestamp::from_str(&iso) {
            return Some(ts);
        }
    }
    parse_epoch_decimal_timestamp(text)
}

/// Parses an arbitrary-precision decimal or scientific-notation Unix epoch-seconds string
/// (e.g. `1700000000.123456`, `1.700000000E9`, `1700000000.9999999996`, `-1.5`) without `f64`
/// precision loss or `nanos == 1_000_000_000` overflow.
fn parse_epoch_decimal_timestamp(raw: &str) -> Option<Timestamp> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (negative, rest) = match trimmed.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let (mantissa, exp) = match rest.find(['e', 'E']) {
        Some(idx) => {
            let m = rest.get(..idx)?;
            let e = rest.get(idx + 1..)?.parse::<i32>().ok()?;
            (m, e)
        }
        None => (rest, 0i32),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if (int_part.is_empty() && frac_part.is_empty())
        || !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }

    // Represent value as digits * 10^(exp - frac_part.len()).
    let mut digits = String::with_capacity(int_part.len() + frac_part.len());
    digits.push_str(int_part);
    digits.push_str(frac_part);
    let frac_len = i32::try_from(frac_part.len()).ok()?;
    let power10 = exp.checked_sub(frac_len)?;

    // Split into whole seconds digits and fractional digits (padded/shifted by power10).
    let digits_len = i32::try_from(digits.len()).ok()?;
    let int_digits_end = digits_len.checked_add(power10)?;

    let (whole_str, frac_str): (String, String) = if int_digits_end <= 0 {
        let leading_zeros = usize::try_from(int_digits_end.unsigned_abs()).ok()?;
        if leading_zeros > 18 {
            return Timestamp::new(0, 0).ok();
        }
        let mut f = String::with_capacity(leading_zeros + digits.len());
        for _ in 0..leading_zeros {
            f.push('0');
        }
        f.push_str(&digits);
        ("0".to_string(), f)
    } else if int_digits_end >= digits_len {
        let trailing_zeros = usize::try_from(int_digits_end - digits_len).ok()?;
        if trailing_zeros > 18 {
            return None;
        }
        let mut w = digits;
        for _ in 0..trailing_zeros {
            w.push('0');
        }
        (w, String::new())
    } else {
        let split = usize::try_from(int_digits_end).ok()?;
        (
            digits.get(..split)?.to_string(),
            digits.get(split..)?.to_string(),
        )
    };

    let mut whole_mag = whole_str.parse::<i64>().ok()?;
    let mut nanos: i32 = 0;
    let frac_bytes = frac_str.as_bytes();
    for idx in 0..9 {
        let d = frac_bytes
            .get(idx)
            .copied()
            .map_or(0, |b| i32::from(b - b'0'));
        nanos = nanos * 10 + d;
    }
    if frac_bytes.get(9).is_some_and(|&b| b >= b'5') {
        nanos += 1;
        if nanos >= 1_000_000_000 {
            nanos -= 1_000_000_000;
            whole_mag = whole_mag.checked_add(1)?;
        }
    }

    let (secs, final_nanos) = if negative {
        if nanos == 0 {
            (whole_mag.checked_neg()?, 0)
        } else {
            (
                whole_mag.checked_neg()?.checked_sub(1)?,
                1_000_000_000 - nanos,
            )
        }
    } else {
        (whole_mag, nanos)
    };
    Timestamp::new(secs, final_nanos).ok()
}

fn format_bq_f32(v: f32) -> String {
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

fn format_bq_f64(v: f64) -> String {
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

/// Converts positional [`ValueRef`] parameters to `BigQuery` REST API `queryParameters` entries.
pub(crate) fn to_query_parameters(params: &[ValueRef<'_>]) -> Vec<JsonValue> {
    params.iter().map(value_ref_to_query_parameter).collect()
}

fn value_ref_to_query_parameter(value: &ValueRef<'_>) -> JsonValue {
    match value {
        ValueRef::Null => json!({
            "parameterType": { "type": "STRING" },
            "parameterValue": {}
        }),
        ValueRef::Bool(v) => json!({
            "parameterType": { "type": "BOOL" },
            "parameterValue": { "value": v.to_string() }
        }),
        ValueRef::I8(v) => param_scalar("INT64", &v.to_string()),
        ValueRef::I16(v) => param_scalar("INT64", &v.to_string()),
        ValueRef::I32(v) => param_scalar("INT64", &v.to_string()),
        ValueRef::I64(v) => param_scalar("INT64", &v.to_string()),
        ValueRef::I128(v) => param_scalar("BIGNUMERIC", &v.to_string()),
        ValueRef::U8(v) => param_scalar("INT64", &v.to_string()),
        ValueRef::U16(v) => param_scalar("INT64", &v.to_string()),
        ValueRef::U32(v) => param_scalar("INT64", &v.to_string()),
        ValueRef::U64(_) | ValueRef::U128(_) => param_scalar("BIGNUMERIC", &value.to_string()),
        ValueRef::F32(v) => param_scalar("FLOAT64", &format_bq_f32(*v)),
        ValueRef::F64(v) => param_scalar("FLOAT64", &format_bq_f64(*v)),
        ValueRef::Decimal(v) => param_scalar(
            if decimal_needs_bignumeric(*v) {
                "BIGNUMERIC"
            } else {
                "NUMERIC"
            },
            &v.to_string(),
        ),
        ValueRef::Str(v) => param_scalar("STRING", v),
        ValueRef::Json(v) => param_scalar("JSON", v),
        ValueRef::Bytes(bytes) => param_scalar("BYTES", &STANDARD.encode(bytes)),
        ValueRef::Date(d) => param_scalar("DATE", &d.to_string()),
        ValueRef::Time(t) => param_scalar("TIME", &t.to_string()),
        ValueRef::DateTime(dt) => param_scalar("DATETIME", &dt.to_string()),
        ValueRef::Timestamp(ts) => param_scalar("TIMESTAMP", &ts.to_string()),
        ValueRef::Uuid(u) => param_scalar("STRING", &u.to_string()),
        ValueRef::Array(items) => {
            let mut elem_type = items
                .iter()
                .find(|item| !item.is_null())
                .map_or("STRING", |first| bq_param_type(&first.as_ref()));
            if elem_type == "NUMERIC"
                && items
                    .iter()
                    .any(|item| matches!(item, Value::Decimal(d) if decimal_needs_bignumeric(*d)))
            {
                elem_type = "BIGNUMERIC";
            }
            let array_values: Vec<JsonValue> = items
                .iter()
                .map(|item| match item.as_ref() {
                    ValueRef::Null => json!({}),
                    ValueRef::Bytes(bytes) => json!({ "value": STANDARD.encode(bytes) }),
                    ValueRef::F32(v) => json!({ "value": format_bq_f32(v) }),
                    ValueRef::F64(v) => json!({ "value": format_bq_f64(v) }),
                    other => json!({ "value": other.to_string() }),
                })
                .collect();
            json!({
                "parameterType": {
                    "type": "ARRAY",
                    "arrayType": { "type": elem_type }
                },
                "parameterValue": {
                    "arrayValues": array_values
                }
            })
        }
        ValueRef::Map(_) => param_scalar("STRING", &value.to_string()),
    }
}

fn param_scalar(bq_type: &str, value: &str) -> JsonValue {
    json!({
        "parameterType": { "type": bq_type },
        "parameterValue": { "value": value }
    })
}

const fn decimal_needs_bignumeric(value: Decimal) -> bool {
    value.scale() > 9
}

const fn bq_param_type(value: &ValueRef<'_>) -> &'static str {
    match value {
        ValueRef::Bool(_) => "BOOL",
        ValueRef::I8(_)
        | ValueRef::I16(_)
        | ValueRef::I32(_)
        | ValueRef::I64(_)
        | ValueRef::U8(_)
        | ValueRef::U16(_)
        | ValueRef::U32(_) => "INT64",
        ValueRef::I128(_) | ValueRef::U64(_) | ValueRef::U128(_) => "BIGNUMERIC",
        ValueRef::F32(_) | ValueRef::F64(_) => "FLOAT64",
        ValueRef::Decimal(v) => {
            if decimal_needs_bignumeric(*v) {
                "BIGNUMERIC"
            } else {
                "NUMERIC"
            }
        }
        ValueRef::Bytes(_) => "BYTES",
        ValueRef::Date(_) => "DATE",
        ValueRef::Time(_) => "TIME",
        ValueRef::DateTime(_) => "DATETIME",
        ValueRef::Timestamp(_) => "TIMESTAMP",
        ValueRef::Json(_) => "JSON",
        _ => "STRING",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn scalar_spec(bq_type: &str) -> ColumnSpec {
        ColumnSpec::from_field(&TableFieldSchema {
            name: "c".to_string(),
            field_type: bq_type.to_string(),
            mode: Some("NULLABLE".to_string()),
            fields: Vec::new(),
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "exercises all BigQuery scalar, array, and struct type conversions"
    )]
    #[test]
    fn test_decode_all_bigquery_types() -> Result<()> {
        assert_eq!(scalar_spec("BOOL").data_type(), DataType::Bool);
        assert_eq!(scalar_spec("INT64").data_type(), DataType::I64);
        assert_eq!(scalar_spec("FLOAT64").data_type(), DataType::F64);
        assert_eq!(scalar_spec("NUMERIC").data_type(), DataType::Decimal);
        assert_eq!(scalar_spec("BYTES").data_type(), DataType::Bytes);
        assert_eq!(scalar_spec("DATE").data_type(), DataType::Date);
        assert_eq!(scalar_spec("TIME").data_type(), DataType::Time);
        assert_eq!(scalar_spec("DATETIME").data_type(), DataType::DateTime);
        assert_eq!(scalar_spec("TIMESTAMP").data_type(), DataType::DateTime);
        assert_eq!(scalar_spec("JSON").data_type(), DataType::Str);
        assert_eq!(scalar_spec("RECORD").data_type(), DataType::Map);
        assert_eq!(scalar_spec("GEOGRAPHY").data_type(), DataType::Str);

        assert_eq!(
            scalar_spec("INT64").decode_value_ref(&json!(null))?,
            ValueRef::Null
        );
        assert_eq!(
            scalar_spec("BOOL").decode_value_ref(&json!("true"))?,
            ValueRef::Bool(true)
        );
        assert_eq!(
            scalar_spec("BOOL").decode_value_ref(&json!(false))?,
            ValueRef::Bool(false)
        );
        assert_eq!(
            scalar_spec("INT64").decode_value_ref(&json!("42"))?,
            ValueRef::I64(42)
        );
        assert_eq!(
            scalar_spec("INT64").decode_value_ref(&json!(42))?,
            ValueRef::I64(42)
        );
        assert_eq!(
            scalar_spec("FLOAT64").decode_value_ref(&json!("3.5"))?,
            ValueRef::F64(3.5)
        );
        assert_eq!(
            scalar_spec("FLOAT64").decode_value_ref(&json!(3.5))?,
            ValueRef::F64(3.5)
        );
        assert!(matches!(
            scalar_spec("FLOAT64").decode_value_ref(&json!("NaN"))?,
            ValueRef::F64(v) if v.is_nan()
        ));
        assert_eq!(
            scalar_spec("FLOAT64").decode_value_ref(&json!("Infinity"))?,
            ValueRef::F64(f64::INFINITY)
        );
        assert_eq!(
            scalar_spec("FLOAT64").decode_value_ref(&json!("-Infinity"))?,
            ValueRef::F64(f64::NEG_INFINITY)
        );
        assert_eq!(
            scalar_spec("NUMERIC").decode_value_ref(&json!("12.34"))?,
            ValueRef::Decimal(Decimal::new(1234, 2))
        );
        assert_eq!(
            scalar_spec("BIGNUMERIC")
                .decode_value_ref(&json!("99999999999999999999999999999999999"))?,
            ValueRef::Str("99999999999999999999999999999999999")
        );
        assert_eq!(
            scalar_spec("STRING").decode_value_ref(&json!("hello"))?,
            ValueRef::Str("hello")
        );
        assert_eq!(
            scalar_spec("JSON").decode_value_ref(&json!("{\"k\":1}"))?,
            ValueRef::Json("{\"k\":1}")
        );
        assert_eq!(
            scalar_spec("DATE").decode_value_ref(&json!("2026-05-01"))?,
            ValueRef::Date(Date::constant(2026, 5, 1))
        );
        assert_eq!(
            scalar_spec("TIME").decode_value_ref(&json!("12:30:45"))?,
            ValueRef::Time(Time::constant(12, 30, 45, 0))
        );
        assert_eq!(
            scalar_spec("DATETIME").decode_value_ref(&json!("2026-05-01 12:30:45"))?,
            ValueRef::DateTime(DateTime::constant(2026, 5, 1, 12, 30, 45, 0))
        );
        assert_eq!(
            scalar_spec("DATETIME").decode_value_ref(&json!("not-a-dt"))?,
            ValueRef::Str("not-a-dt")
        );
        assert_eq!(
            scalar_spec("TIMESTAMP").decode_value_ref(&json!("1.700000000E9"))?,
            ValueRef::Timestamp(Timestamp::new(1_700_000_000, 0)?)
        );
        assert_eq!(
            scalar_spec("TIMESTAMP").decode_value_ref(&json!("2026-05-01T12:30:45Z"))?,
            ValueRef::Timestamp(Timestamp::from_str("2026-05-01T12:30:45Z")?)
        );
        assert_eq!(
            scalar_spec("TIMESTAMP").decode_value_ref(&json!("2026-05-01 12:30:45 UTC"))?,
            ValueRef::Timestamp(Timestamp::from_str("2026-05-01T12:30:45Z")?)
        );
        assert_eq!(
            scalar_spec("TIMESTAMP").decode_value_ref(&json!("bad-ts"))?,
            ValueRef::Str("bad-ts")
        );

        assert_eq!(
            scalar_spec("BYTES").decode_owned(&json!("aGVsbG8="))?,
            Value::Bytes(b"hello".to_vec())
        );
        assert!(
            scalar_spec("BYTES")
                .decode_value_ref(&json!("aGVsbG8="))
                .is_err()
        );

        let array_spec = ColumnSpec::from_field(&TableFieldSchema {
            name: "tags".to_string(),
            field_type: "STRING".to_string(),
            mode: Some("REPEATED".to_string()),
            fields: Vec::new(),
        });
        assert_eq!(array_spec.data_type(), DataType::Array);
        assert_eq!(array_spec.native_type, "ARRAY<STRING>");
        assert_eq!(
            array_spec.decode_owned(&json!([{"v": "a"}, {"v": "b"}]))?,
            Value::Array(vec![
                Value::String("a".to_string()),
                Value::String("b".to_string()),
            ])
        );

        let struct_spec = ColumnSpec::from_field(&TableFieldSchema {
            name: "info".to_string(),
            field_type: "RECORD".to_string(),
            mode: Some("REQUIRED".to_string()),
            fields: vec![
                TableFieldSchema {
                    name: "id".to_string(),
                    field_type: "INT64".to_string(),
                    mode: None,
                    fields: Vec::new(),
                },
                TableFieldSchema {
                    name: "label".to_string(),
                    field_type: "STRING".to_string(),
                    mode: None,
                    fields: Vec::new(),
                },
            ],
        });
        assert_eq!(struct_spec.nullable, Some(false));
        let decoded_struct =
            struct_spec.decode_owned(&json!({"f": [{"v": "7"}, {"v": "ok"}, {"v": "extra"}]}))?;
        assert!(matches!(decoded_struct, Value::Map(_)));

        assert!(
            scalar_spec("BOOL")
                .decode_value_ref(&json!("nope"))
                .is_err()
        );
        assert!(
            scalar_spec("INT64")
                .decode_value_ref(&json!("nope"))
                .is_err()
        );
        assert!(
            scalar_spec("FLOAT64")
                .decode_value_ref(&json!("nope"))
                .is_err()
        );
        assert!(scalar_spec("BYTES").decode_owned(&json!("!!!")).is_err());
        assert!(array_spec.decode_owned(&json!("not-array")).is_err());
        assert!(struct_spec.decode_owned(&json!({})).is_err());
        Ok(())
    }

    #[test]
    fn test_to_query_parameters_all_variants() {
        let mut map = IndexMap::new();
        map.insert(Value::String("k".to_string()), Value::I32(1));
        let arr = [Value::I64(1), Value::Null, Value::Bytes(b"hi".to_vec())];
        let values = [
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
            ValueRef::Str("hi"),
            ValueRef::Json("{\"a\":1}"),
            ValueRef::Bytes(b"hi"),
            ValueRef::Date(Date::constant(2026, 1, 2)),
            ValueRef::Time(Time::constant(1, 2, 3, 0)),
            ValueRef::DateTime(DateTime::constant(2026, 1, 2, 3, 4, 5, 0)),
            ValueRef::Timestamp(Timestamp::UNIX_EPOCH),
            ValueRef::Uuid(Uuid::nil()),
            ValueRef::Array(&arr),
            ValueRef::Map(&map),
        ];
        let params = to_query_parameters(&values);
        assert_eq!(params.len(), values.len());
        assert_eq!(
            params.get(1).and_then(|p| p.pointer("/parameterType/type")),
            Some(&json!("BOOL"))
        );
        assert_eq!(
            params
                .get(17)
                .and_then(|p| p.pointer("/parameterValue/value")),
            Some(&json!("aGk="))
        );
        assert_eq!(
            params
                .get(23)
                .and_then(|p| p.pointer("/parameterType/type")),
            Some(&json!("ARRAY"))
        );
        assert_eq!(
            params
                .get(23)
                .and_then(|p| p.pointer("/parameterType/arrayType/type")),
            Some(&json!("INT64"))
        );

        // Cover bq_param_type arms
        assert_eq!(bq_param_type(&ValueRef::Bool(true)), "BOOL");
        assert_eq!(bq_param_type(&ValueRef::I128(1)), "BIGNUMERIC");
        assert_eq!(bq_param_type(&ValueRef::F64(1.0)), "FLOAT64");
        assert_eq!(bq_param_type(&ValueRef::Decimal(Decimal::ZERO)), "NUMERIC");
        assert_eq!(bq_param_type(&ValueRef::Bytes(b"a")), "BYTES");
        assert_eq!(
            bq_param_type(&ValueRef::Date(Date::constant(2026, 1, 1))),
            "DATE"
        );
        assert_eq!(
            bq_param_type(&ValueRef::Time(Time::constant(0, 0, 0, 0))),
            "TIME"
        );
        assert_eq!(
            bq_param_type(&ValueRef::DateTime(DateTime::constant(
                2026, 1, 1, 0, 0, 0, 0
            ))),
            "DATETIME"
        );
        assert_eq!(
            bq_param_type(&ValueRef::Timestamp(Timestamp::UNIX_EPOCH)),
            "TIMESTAMP"
        );
        assert_eq!(bq_param_type(&ValueRef::Json("{}")), "JSON");
        assert_eq!(bq_param_type(&ValueRef::Str("s")), "STRING");

        // MEDIUM-15: Decimals with scale > 9 bind as BIGNUMERIC (scalar and inside arrays)
        let small_dec: Decimal = "12.345678901".parse().expect("decimal");
        let big_dec: Decimal = "12.1234567890".parse().expect("decimal");
        assert_eq!(bq_param_type(&ValueRef::Decimal(small_dec)), "NUMERIC");
        assert_eq!(bq_param_type(&ValueRef::Decimal(big_dec)), "BIGNUMERIC");
        let arr_param = value_ref_to_query_parameter(&ValueRef::Array(&[
            Value::Decimal(small_dec),
            Value::Decimal(big_dec),
        ]));
        assert_eq!(
            arr_param["parameterType"]["arrayType"]["type"],
            json!("BIGNUMERIC")
        );
    }

    #[test]
    fn test_decode_fallbacks_and_edge_cases() -> Result<()> {
        let ts_spec = ColumnSpec::from_field(&TableFieldSchema {
            name: "ts".to_string(),
            field_type: "TIMESTAMP".to_string(),
            mode: None,
            fields: Vec::new(),
        });
        assert_eq!(
            ts_spec.decode_value_ref(&json!("not-a-timestamp"))?,
            ValueRef::Str("not-a-timestamp")
        );
        assert!(parse_bq_timestamp("2026-01-02 03:04:05 UTC").is_some());
        assert!(parse_bq_timestamp("invalid").is_none());

        let bytes_spec = ColumnSpec::from_field(&TableFieldSchema {
            name: "b".to_string(),
            field_type: "BYTES".to_string(),
            mode: None,
            fields: Vec::new(),
        });
        assert!(bytes_spec.decode_value_ref(&json!("aGk=")).is_err());
        assert_eq!(bytes_spec.decode_owned(&json!(null))?, Value::Null);
        assert!(ts_spec.decode_value_ref(&json!(false)).is_err());

        // Record with unnamed extra fields (Null, String, Number)
        let record_spec = ColumnSpec::from_field(&TableFieldSchema {
            name: "rec".to_string(),
            field_type: "STRUCT".to_string(),
            mode: None,
            fields: Vec::new(),
        });
        let val = record_spec.decode_owned(&json!({
            "f": [{"v": null}, {"v": "hi"}, {"v": 42}]
        }))?;
        let mut expected = IndexMap::new();
        expected.insert(Value::String("0".to_string()), Value::Null);
        expected.insert(
            Value::String("1".to_string()),
            Value::String("hi".to_string()),
        );
        expected.insert(
            Value::String("2".to_string()),
            Value::String("42".to_string()),
        );
        assert_eq!(val, Value::Map(Box::new(expected)));
        Ok(())
    }

    #[test]
    fn test_repeated_values_and_invalid_timestamp_formats() {
        let mut repeated = scalar_spec("INT64");
        repeated.repeated = true;
        assert!(repeated.decode_value_ref(&json!([])).is_err());
        assert_eq!(parse_bq_timestamp("invalid UTC"), None);
        assert_eq!(parse_bq_timestamp("1.0e30"), None);
    }
}
