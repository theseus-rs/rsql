use crate::error::{Error, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use icu::calendar::Date as IcuDate;
use icu::datetime::DateTimeFormatter;
use icu::datetime::fieldsets;
use icu::decimal::DecimalFormatter;
use icu::decimal::input::Decimal as IcuDecimal;
use icu::decimal::options::DecimalFormatterOptions;
use icu::locale::Locale as IcuLocale;
use icu::locale::locale;
use icu::time::DateTime as IcuDateTime;
use icu::time::Time as IcuTime;
use indexmap::IndexMap;
use jiff::civil::{Date, DateTime, Time};
use jiff_icu::ConvertFrom;
use rust_decimal::Decimal;
use serde::{Serialize, Serializer};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::str::FromStr;
use uuid::Uuid;

/// Caches ICU formatters for a given locale to avoid repeated construction.
#[derive(Debug)]
pub struct ValueFormatter {
    locale_name: String,
    decimal_formatter: DecimalFormatter,
    date_formatter: DateTimeFormatter<fieldsets::YMD>,
    time_formatter: DateTimeFormatter<fieldsets::T>,
    datetime_formatter: DateTimeFormatter<fieldsets::YMDT>,
}

impl ValueFormatter {
    /// Create a new `ValueFormatter` for the given locale string (e.g. "en", "de", "fr").
    /// Falls back to "en" if the locale cannot be parsed.
    ///
    /// # Errors
    /// Returns an error if ICU cannot construct a formatter for the locale.
    pub fn new(locale: &str) -> Result<Self> {
        let icu_locale = IcuLocale::from_str(locale).unwrap_or(locale!("en"));
        let locale_name = locale.to_string();

        let decimal_formatter =
            DecimalFormatter::try_new((&icu_locale).into(), DecimalFormatterOptions::default())
                .map_err(|error| Error::ConversionError(error.to_string()))?;
        let date_formatter =
            DateTimeFormatter::try_new((&icu_locale).into(), fieldsets::YMD::medium())
                .map_err(|error| Error::ConversionError(error.to_string()))?;
        let time_formatter =
            DateTimeFormatter::try_new((&icu_locale).into(), fieldsets::T::medium())
                .map_err(|error| Error::ConversionError(error.to_string()))?;
        let datetime_formatter =
            DateTimeFormatter::try_new((&icu_locale).into(), fieldsets::YMDT::medium())
                .map_err(|error| Error::ConversionError(error.to_string()))?;

        Ok(Self {
            locale_name,
            decimal_formatter,
            date_formatter,
            time_formatter,
            datetime_formatter,
        })
    }

    /// Get the locale name string.
    #[must_use]
    pub fn locale_name(&self) -> &str {
        &self.locale_name
    }

    /// Format an integer using the cached decimal formatter.
    #[must_use]
    pub fn format_integer<T: Into<IcuDecimal>>(&self, value: T) -> String {
        self.decimal_formatter.format_to_string(&value.into())
    }

    /// Format a jiff Date using the cached date formatter.
    #[must_use]
    pub fn format_date(&self, value: &Date) -> String {
        let icu_date = IcuDate::convert_from(*value);
        self.date_formatter.format(&icu_date).to_string()
    }

    /// Format a jiff Time using the cached time formatter.
    #[must_use]
    pub fn format_time(&self, value: &Time) -> String {
        let icu_time = IcuTime::convert_from(*value);
        self.time_formatter.format(&icu_time).to_string()
    }

    /// Format a jiff `DateTime` using the cached datetime formatter.
    #[must_use]
    pub fn format_datetime(&self, value: &DateTime) -> String {
        let icu_dt = IcuDateTime::convert_from(*value);
        self.datetime_formatter.format(&icu_dt).to_string()
    }
}

/// A typed value stored in a query result cell or passed as a SQL parameter.
///
/// # Examples
///
/// ```
/// use rsql_driver::{Value, ValueFormatter};
///
/// let value = Value::I64(1_000_000);
/// assert!(value.is_numeric());
/// assert!(!value.is_null());
///
/// let formatter = ValueFormatter::new("en")?;
/// assert_eq!(value.to_formatted_string(&formatter), "1,000,000");
/// # Ok::<(), rsql_driver::Error>(())
/// ```
#[derive(Clone, Debug)]
pub enum Value {
    /// SQL `NULL` value.
    Null,
    /// Boolean value.
    Bool(bool),
    /// Binary byte sequence.
    Bytes(Vec<u8>),
    /// Signed 8-bit integer.
    I8(i8),
    /// Signed 16-bit integer.
    I16(i16),
    /// Signed 32-bit integer.
    I32(i32),
    /// Signed 64-bit integer.
    I64(i64),
    /// Signed 128-bit integer.
    I128(i128),
    /// Unsigned 8-bit integer.
    U8(u8),
    /// Unsigned 16-bit integer.
    U16(u16),
    /// Unsigned 32-bit integer.
    U32(u32),
    /// Unsigned 64-bit integer.
    U64(u64),
    /// Unsigned 128-bit integer.
    U128(u128),
    /// 32-bit floating-point number.
    F32(f32),
    /// 64-bit floating-point number.
    F64(f64),
    /// UTF-8 string value.
    String(String),
    /// Fixed-point decimal number.
    Decimal(Decimal),
    /// Calendar date without a time component.
    Date(Date),
    /// Wall-clock time without a date component.
    Time(Time),
    /// Civil date and time without a time zone.
    DateTime(DateTime),
    /// Universally unique identifier (UUID).
    Uuid(Uuid),
    /// Ordered list of values.
    Array(Vec<Self>),
    /// Ordered map of key-value pairs.
    Map(IndexMap<Self, Self>),
}

impl Value {
    /// Formats this value as a locale-aware string using the given [`ValueFormatter`].
    #[must_use]
    pub fn to_formatted_string(&self, formatter: &ValueFormatter) -> String {
        match self {
            Self::Null => "null".to_string(),
            Self::Bool(value) => value.to_string(),
            Self::Bytes(bytes) => STANDARD.encode(bytes),
            Self::I8(value) => formatter.format_integer(*value),
            Self::I16(value) => formatter.format_integer(*value),
            Self::I32(value) => formatter.format_integer(*value),
            Self::I64(value) => formatter.format_integer(*value),
            Self::I128(value) => formatter.format_integer(*value),
            Self::U8(value) => formatter.format_integer(*value),
            Self::U16(value) => formatter.format_integer(*value),
            Self::U32(value) => formatter.format_integer(*value),
            Self::U64(value) => formatter.format_integer(*value),
            Self::U128(value) => formatter.format_integer(*value),
            Self::F32(value) => value.to_string(),
            Self::F64(value) => value.to_string(),
            Self::String(value) => value.clone(),
            Self::Decimal(value) => value.to_string(),
            Self::Date(value) => {
                // TODO: add localized date formatting
                // formatter.format_date(value)
                value.to_string()
            }
            Self::Time(value) => {
                // TODO: add localized time formatting
                // formatter.format_time(value)
                value.to_string()
            }
            Self::DateTime(value) => {
                // TODO: add localized datetime formatting
                // formatter.format_datetime(value)
                value.to_string()
            }
            Self::Uuid(value) => value.to_string(),
            Self::Array(value) => {
                let locale = formatter.locale_name();
                let list_delimiter = t!("list_delimiter", locale = locale).to_string();
                value
                    .iter()
                    .map(|value| value.to_formatted_string(formatter))
                    .collect::<Vec<String>>()
                    .join(list_delimiter.as_str())
            }
            Self::Map(value) => {
                let locale = formatter.locale_name();
                let key_value_delimiter = t!("key_value_delimiter", locale = locale).to_string();
                let list_delimiter = t!("list_delimiter", locale = locale).to_string();
                value
                    .iter()
                    .map(|(key, value)| {
                        format!(
                            "{}{}{}",
                            key.to_formatted_string(formatter),
                            key_value_delimiter,
                            value.to_formatted_string(formatter)
                        )
                    })
                    .collect::<Vec<String>>()
                    .join(list_delimiter.as_str())
            }
        }
    }

    /// Returns `true` if this value is [`Value::Null`].
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Returns `true` if this value is an integer, floating-point, or decimal number.
    #[must_use]
    pub const fn is_numeric(&self) -> bool {
        #[expect(
            clippy::match_like_matches_macro,
            reason = "grouped by signed, unsigned, and floating-point numeric types for readability"
        )]
        match self {
            Self::I8(_) | Self::I16(_) | Self::I32(_) | Self::I64(_) | Self::I128(_) => true,
            Self::U8(_) | Self::U16(_) | Self::U32(_) | Self::U64(_) | Self::U128(_) => true,
            Self::F32(_) | Self::F64(_) | Self::Decimal(_) => true,
            _ => false,
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let string_value = match self {
            Self::Null => "null".to_string(),
            Self::Bool(value) => value.to_string(),
            Self::Bytes(bytes) => STANDARD.encode(bytes),
            Self::I8(value) => value.to_string(),
            Self::I16(value) => value.to_string(),
            Self::I32(value) => value.to_string(),
            Self::I64(value) => value.to_string(),
            Self::I128(value) => value.to_string(),
            Self::U8(value) => value.to_string(),
            Self::U16(value) => value.to_string(),
            Self::U32(value) => value.to_string(),
            Self::U64(value) => value.to_string(),
            Self::U128(value) => value.to_string(),
            Self::F32(value) => value.to_string(),
            Self::F64(value) => value.to_string(),
            Self::String(value) => value.clone(),
            Self::Decimal(value) => value.to_string(),
            Self::Date(value) => value.to_string(),
            Self::Time(value) => value.to_string(),
            Self::DateTime(value) => value.to_string(),
            Self::Uuid(value) => value.to_string(),
            Self::Array(value) => value
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<String>>()
                .join(", "),
            Self::Map(value) => value
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect::<Vec<String>>()
                .join(", "),
        };
        write!(f, "{string_value}")
    }
}

impl Eq for Value {}

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        match self {
            Self::Null => 0.hash(state),
            Self::Bool(value) => value.hash(state),
            Self::Bytes(value) => value.hash(state),
            Self::I8(value) => value.hash(state),
            Self::I16(value) => value.hash(state),
            Self::I32(value) => value.hash(state),
            Self::I64(value) => value.hash(state),
            Self::I128(value) => value.hash(state),
            Self::U8(value) => value.hash(state),
            Self::U16(value) => value.hash(state),
            Self::U32(value) => value.hash(state),
            Self::U64(value) => value.hash(state),
            Self::U128(value) => value.hash(state),
            Self::F32(value) => value.to_bits().hash(state),
            Self::F64(value) => value.to_bits().hash(state),
            Self::String(value) => value.hash(state),
            Self::Decimal(value) => value.hash(state),
            Self::Date(value) => value.hash(state),
            Self::Time(value) => value.hash(state),
            Self::DateTime(value) => value.hash(state),
            Self::Uuid(value) => value.hash(state),
            Self::Array(value) => value.hash(state),
            Self::Map(value) => {
                for (key, value) in value {
                    key.hash(state);
                    value.hash(state);
                }
            }
        }
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Bytes(a), Self::Bytes(b)) => a == b,
            (Self::I8(a), Self::I8(b)) => a == b,
            (Self::I16(a), Self::I16(b)) => a == b,
            (Self::I32(a), Self::I32(b)) => a == b,
            (Self::I64(a), Self::I64(b)) => a == b,
            (Self::I128(a), Self::I128(b)) => a == b,
            (Self::U8(a), Self::U8(b)) => a == b,
            (Self::U16(a), Self::U16(b)) => a == b,
            (Self::U32(a), Self::U32(b)) => a == b,
            (Self::U64(a), Self::U64(b)) => a == b,
            (Self::U128(a), Self::U128(b)) => a == b,
            (Self::F32(a), Self::F32(b)) => a == b,
            (Self::F64(a), Self::F64(b)) => a == b,
            (Self::String(a), Self::String(b)) => a == b,
            (Self::Decimal(a), Self::Decimal(b)) => a == b,
            (Self::Date(a), Self::Date(b)) => a == b,
            (Self::Time(a), Self::Time(b)) => a == b,
            (Self::DateTime(a), Self::DateTime(b)) => a == b,
            (Self::Uuid(a), Self::Uuid(b)) => a == b,
            (Self::Array(a), Self::Array(b)) => a == b,
            (Self::Map(a), Self::Map(b)) => {
                if a.len() != b.len() {
                    return false;
                }

                // Compare keys and values in an order-dependent manner
                a.iter()
                    .zip(b.iter())
                    .all(|((a_key, a_value), (b_key, b_value))| {
                        a_key == b_key && a_value == b_value
                    })
            }
            _ => false,
        }
    }
}

impl Serialize for Value {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Null => serializer.serialize_none(),
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Bytes(value) => serializer.serialize_bytes(value),
            Self::I8(value) => serializer.serialize_i8(*value),
            Self::I16(value) => serializer.serialize_i16(*value),
            Self::I32(value) => serializer.serialize_i32(*value),
            Self::I64(value) => serializer.serialize_i64(*value),
            Self::I128(value) => serializer.serialize_str(&value.to_string()),
            Self::U8(value) => serializer.serialize_u8(*value),
            Self::U16(value) => serializer.serialize_u16(*value),
            Self::U32(value) => serializer.serialize_u32(*value),
            Self::U64(value) => serializer.serialize_u64(*value),
            Self::U128(value) => serializer.serialize_str(&value.to_string()),
            Self::F32(value) => serializer.serialize_f32(*value),
            Self::F64(value) => serializer.serialize_f64(*value),
            Self::String(value) => serializer.serialize_str(value),
            Self::Decimal(value) => serializer.serialize_str(&value.to_string()),
            Self::Date(value) => serializer.serialize_str(&value.to_string()),
            Self::Time(value) => serializer.serialize_str(&value.to_string()),
            Self::DateTime(value) => serializer.serialize_str(&value.to_string()),
            Self::Uuid(value) => serializer.serialize_str(&value.to_string()),
            Self::Array(value) => value.serialize(serializer),
            Self::Map(value) => value.serialize(serializer),
        }
    }
}

impl From<Option<Self>> for Value {
    fn from(value: Option<Self>) -> Self {
        value.unwrap_or(Self::Null)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<Vec<u8>> for Value {
    fn from(value: Vec<u8>) -> Self {
        Self::Bytes(value)
    }
}

impl From<i8> for Value {
    fn from(value: i8) -> Self {
        Self::I8(value)
    }
}

impl From<u8> for Value {
    fn from(value: u8) -> Self {
        Self::U8(value)
    }
}

impl From<i16> for Value {
    fn from(value: i16) -> Self {
        Self::I16(value)
    }
}

impl From<u16> for Value {
    fn from(value: u16) -> Self {
        Self::U16(value)
    }
}

impl From<i32> for Value {
    fn from(value: i32) -> Self {
        Self::I32(value)
    }
}

impl From<u32> for Value {
    fn from(value: u32) -> Self {
        Self::U32(value)
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::I64(value)
    }
}

impl From<u64> for Value {
    fn from(value: u64) -> Self {
        Self::U64(value)
    }
}

impl From<isize> for Value {
    fn from(value: isize) -> Self {
        Self::I64(value as i64)
    }
}

impl From<usize> for Value {
    fn from(value: usize) -> Self {
        Self::U64(value as u64)
    }
}

impl From<i128> for Value {
    fn from(value: i128) -> Self {
        Self::I128(value)
    }
}

impl From<u128> for Value {
    fn from(value: u128) -> Self {
        Self::U128(value)
    }
}

impl From<f32> for Value {
    fn from(value: f32) -> Self {
        Self::F32(value)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::F64(value)
    }
}

impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_string())
    }
}

impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<Decimal> for Value {
    fn from(value: Decimal) -> Self {
        Self::Decimal(value)
    }
}

impl From<Date> for Value {
    fn from(value: Date) -> Self {
        Self::Date(value)
    }
}

impl From<Time> for Value {
    fn from(value: Time) -> Self {
        Self::Time(value)
    }
}

impl From<DateTime> for Value {
    fn from(value: DateTime) -> Self {
        Self::DateTime(value)
    }
}

impl From<Uuid> for Value {
    fn from(value: Uuid) -> Self {
        Self::Uuid(value)
    }
}

#[cfg(feature = "json")]
impl From<serde_json::Value> for Value {
    fn from(value: serde_json::Value) -> Self {
        match value {
            serde_json::Value::Null => Self::Null,
            serde_json::Value::Bool(value) => Self::Bool(value),
            serde_json::Value::Number(value) => {
                if let Some(value) = value.as_u64() {
                    Self::U64(value)
                } else if let Some(value) = value.as_i64() {
                    Self::I64(value)
                } else if let Some(value) = value.as_f64() {
                    Self::F64(value)
                } else {
                    Self::Null
                }
            }
            serde_json::Value::String(value) => Self::String(value),
            serde_json::Value::Array(value) => {
                let value = value.into_iter().map(Self::from).collect::<Vec<Self>>();
                Self::Array(value)
            }
            serde_json::Value::Object(value) => {
                let value = value
                    .into_iter()
                    .map(|(key, value)| (Self::String(key), Self::from(value)))
                    .collect::<IndexMap<Self, Self>>();
                Self::Map(value)
            }
        }
    }
}

impl From<Vec<Self>> for Value {
    fn from(value: Vec<Self>) -> Self {
        Self::Array(value)
    }
}

impl From<IndexMap<Self, Self>> for Value {
    fn from(value: IndexMap<Self, Self>) -> Self {
        Self::Map(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use jiff::civil;
    use jiff::civil::DateTime;
    use serde_json::json;
    use std::str::FromStr;
    use uuid::Uuid;

    fn en_formatter() -> ValueFormatter {
        ValueFormatter::new("en").expect("English value formatter")
    }

    #[test]
    fn test_null() {
        let fmt = en_formatter();
        assert!(Value::Null.is_null());
        assert!(!Value::Null.is_numeric());
        assert_eq!(Value::Null.to_formatted_string(&fmt), "null");
        assert_eq!(Value::Null.to_string(), "null");
        assert_eq!(json!(Value::Null), json!(serde_json::Value::Null));
    }

    #[test]
    fn test_bool() {
        let fmt = en_formatter();
        assert!(!Value::Bool(true).is_null());
        assert!(!Value::Bool(true).is_numeric());
        assert_eq!(Value::Bool(true).to_formatted_string(&fmt), "true");
        assert_eq!(Value::Bool(true).to_string(), "true");
        assert_eq!(json!(Value::Bool(true)), json!(true));
    }

    #[test]
    fn test_bytes() {
        let fmt = en_formatter();
        assert!(!Value::Bytes(vec![114, 117, 115, 116]).is_null());
        assert!(!Value::Bytes(vec![114, 117, 115, 116]).is_numeric());
        assert_eq!(
            Value::Bytes(vec![114, 117, 115, 116]).to_formatted_string(&fmt),
            "cnVzdA=="
        );
        assert_eq!(
            Value::Bytes(vec![114, 117, 115, 116]).to_string(),
            "cnVzdA=="
        );
        assert_eq!(
            json!(Value::Bytes(vec![114, 117, 115, 116])),
            serde_json::Value::Array(vec![
                serde_json::Value::Number(serde_json::Number::from(114)),
                serde_json::Value::Number(serde_json::Number::from(117)),
                serde_json::Value::Number(serde_json::Number::from(115)),
                serde_json::Value::Number(serde_json::Number::from(116))
            ])
        );
    }

    #[test]
    fn test_i8() {
        let fmt = en_formatter();
        assert!(!Value::I8(i8::MIN).is_null());
        assert!(Value::I8(i8::MIN).is_numeric());
        assert_eq!(Value::I8(i8::MIN).to_formatted_string(&fmt), "-128");
        assert_eq!(Value::I8(i8::MAX).to_formatted_string(&fmt), "127");

        assert_eq!(Value::I8(i8::MIN).to_string(), "-128");
        assert_eq!(Value::I8(i8::MAX).to_string(), "127");

        assert_eq!(json!(Value::I8(i8::MIN)), json!(i8::MIN));
        assert_eq!(json!(Value::I8(i8::MAX)), json!(i8::MAX));
    }

    #[test]
    fn test_i16() {
        let fmt = en_formatter();
        assert!(!Value::I16(i16::MIN).is_null());
        assert!(Value::I16(i16::MIN).is_numeric());
        assert_eq!(Value::I16(i16::MIN).to_formatted_string(&fmt), "-32,768");
        assert_eq!(Value::I16(i16::MAX).to_formatted_string(&fmt), "32,767");

        assert_eq!(Value::I16(i16::MIN).to_string(), "-32768");
        assert_eq!(Value::I16(i16::MAX).to_string(), "32767");

        assert_eq!(json!(Value::I16(i16::MIN)), json!(i16::MIN));
        assert_eq!(json!(Value::I16(i16::MAX)), json!(i16::MAX));
    }

    #[test]
    fn test_i32() {
        let fmt = en_formatter();
        assert!(!Value::I32(i32::MIN).is_null());
        assert!(Value::I32(i32::MIN).is_numeric());
        assert_eq!(
            Value::I32(i32::MIN).to_formatted_string(&fmt),
            "-2,147,483,648"
        );
        assert_eq!(
            Value::I32(i32::MAX).to_formatted_string(&fmt),
            "2,147,483,647"
        );

        assert_eq!(Value::I32(i32::MIN).to_string(), "-2147483648");
        assert_eq!(Value::I32(i32::MAX).to_string(), "2147483647");

        assert_eq!(json!(Value::I32(i32::MIN)), json!(i32::MIN));
        assert_eq!(json!(Value::I32(i32::MAX)), json!(i32::MAX));
    }

    #[test]
    fn test_i64() {
        let fmt = en_formatter();
        assert!(!Value::I64(i64::MIN).is_null());
        assert!(Value::I64(i64::MIN).is_numeric());
        assert_eq!(
            Value::I64(i64::MIN).to_formatted_string(&fmt),
            "-9,223,372,036,854,775,808"
        );
        assert_eq!(
            Value::I64(i64::MAX).to_formatted_string(&fmt),
            "9,223,372,036,854,775,807"
        );

        assert_eq!(Value::I64(i64::MIN).to_string(), "-9223372036854775808");
        assert_eq!(Value::I64(i64::MAX).to_string(), "9223372036854775807");

        assert_eq!(json!(Value::I64(i64::MIN)), json!(i64::MIN));
        assert_eq!(json!(Value::I64(i64::MAX)), json!(i64::MAX));
    }

    #[test]
    fn test_i128() {
        let fmt = en_formatter();
        assert!(!Value::I128(i128::MIN).is_null());
        assert!(Value::I128(i128::MIN).is_numeric());
        assert_eq!(
            Value::I128(i128::MIN).to_formatted_string(&fmt),
            "-170,141,183,460,469,231,731,687,303,715,884,105,728"
        );
        assert_eq!(
            Value::I128(i128::MAX).to_formatted_string(&fmt),
            "170,141,183,460,469,231,731,687,303,715,884,105,727"
        );

        assert_eq!(
            Value::I128(i128::MIN).to_string(),
            "-170141183460469231731687303715884105728"
        );
        assert_eq!(
            Value::I128(i128::MAX).to_string(),
            "170141183460469231731687303715884105727"
        );
    }

    #[test]
    fn test_u8() {
        let fmt = en_formatter();
        assert!(!Value::U8(u8::MAX).is_null());
        assert!(Value::U8(u8::MAX).is_numeric());
        assert_eq!(Value::U8(u8::MAX).to_formatted_string(&fmt), "255");
        assert_eq!(Value::U8(u8::MAX).to_string(), "255");
        assert_eq!(json!(Value::U8(u8::MAX)), json!(u8::MAX));
    }

    #[test]
    fn test_u16() {
        let fmt = en_formatter();
        assert!(!Value::U16(u16::MAX).is_null());
        assert!(Value::U16(u16::MAX).is_numeric());
        assert_eq!(Value::U16(u16::MAX).to_formatted_string(&fmt), "65,535");
        assert_eq!(Value::U16(u16::MAX).to_string(), "65535");
        assert_eq!(json!(Value::U16(u16::MAX)), json!(u16::MAX));
    }

    #[test]
    fn test_u32() {
        let fmt = en_formatter();
        assert!(!Value::U32(u32::MAX).is_null());
        assert!(Value::U32(u32::MAX).is_numeric());
        assert_eq!(
            Value::U32(u32::MAX).to_formatted_string(&fmt),
            "4,294,967,295"
        );
        assert_eq!(Value::U32(u32::MAX).to_string(), "4294967295");
        assert_eq!(json!(Value::U32(u32::MAX)), json!(u32::MAX));
    }

    #[test]
    fn test_u64() {
        let fmt = en_formatter();
        assert!(!Value::U64(u64::MAX).is_null());
        assert!(Value::U64(u64::MAX).is_numeric());
        assert_eq!(
            Value::U64(u64::MAX).to_formatted_string(&fmt),
            "18,446,744,073,709,551,615"
        );
        assert_eq!(Value::U64(u64::MAX).to_string(), "18446744073709551615");
        assert_eq!(json!(Value::U64(u64::MAX)), json!(u64::MAX));
    }

    #[test]
    fn test_u128() {
        let fmt = en_formatter();
        assert!(!Value::U128(u128::MAX).is_null());
        assert!(Value::U128(u128::MAX).is_numeric());
        assert_eq!(
            Value::U128(u128::MAX).to_formatted_string(&fmt),
            "340,282,366,920,938,463,463,374,607,431,768,211,455"
        );
        assert_eq!(
            Value::U128(u128::MAX).to_string(),
            "340282366920938463463374607431768211455"
        );
    }

    #[test]
    fn test_f32() {
        let fmt = en_formatter();
        assert!(!Value::F32(12_345.678).is_null());
        assert!(Value::F32(12_345.678).is_numeric());
        assert!(
            Value::F32(12_345.678)
                .to_formatted_string(&fmt)
                .starts_with("12345.")
        );
        assert!(Value::F32(12_345.678).to_string().starts_with("12345."));
        assert_eq!(json!(Value::F32(12_345.0)), json!(12_345.0));
    }

    #[test]
    fn test_f64() {
        let fmt = en_formatter();
        assert!(!Value::F64(12_345.678_90).is_null());
        assert!(Value::F64(12_345.678_90).is_numeric());
        assert!(
            Value::F64(12_345.678_90)
                .to_formatted_string(&fmt)
                .starts_with("12345.")
        );
        assert!(Value::F64(12_345.678_90).to_string().starts_with("12345."));
        assert_eq!(json!(Value::F64(12_345.678_90)), json!(12_345.678_90));
    }

    #[test]
    fn test_string() {
        let fmt = en_formatter();
        assert!(!Value::String("foo".to_string()).is_null());
        assert!(!Value::String("foo".to_string()).is_numeric());
        assert_eq!(
            Value::String("foo".to_string()).to_formatted_string(&fmt),
            "foo"
        );
        assert_eq!(Value::String("foo".to_string()).to_string(), "foo");
        assert_eq!(
            json!(Value::String("foo".to_string())),
            json!("foo".to_string())
        );
    }

    #[test]
    fn test_decimal() {
        let fmt = en_formatter();
        let decimal = Decimal::from_str("12345.6789").expect("Invalid decimal");
        assert!(!Value::Decimal(decimal).is_null());
        assert!(Value::Decimal(decimal).is_numeric());
        assert_eq!(
            Value::Decimal(decimal).to_formatted_string(&fmt),
            "12345.6789"
        );
        assert_eq!(Value::Decimal(decimal).to_string(), "12345.6789");
        assert_eq!(
            json!(Value::Decimal(decimal)),
            json!("12345.6789".to_string())
        );
    }

    #[test]
    fn test_date() {
        let fmt = en_formatter();
        let date = civil::date(2000, 12, 31);
        assert!(!Value::Date(date).is_null());
        assert!(!Value::Date(date).is_numeric());
        assert_eq!(Value::Date(date).to_formatted_string(&fmt), "2000-12-31");
        assert_eq!(Value::Date(date).to_string(), "2000-12-31");
        assert_eq!(json!(Value::Date(date)), json!("2000-12-31"));
    }

    #[test]
    fn test_time() {
        let fmt = en_formatter();
        let time = civil::time(12, 13, 14, 15);
        assert!(!Value::Time(time).is_null());
        assert!(!Value::Time(time).is_numeric());
        assert_eq!(
            Value::Time(time).to_formatted_string(&fmt),
            "12:13:14.000000015"
        );
        assert_eq!(Value::Time(time).to_string(), "12:13:14.000000015");
        assert_eq!(json!(Value::Time(time)), json!("12:13:14.000000015"));
    }

    #[test]
    fn test_datetime() {
        let fmt = en_formatter();
        let date = civil::date(2000, 12, 31);
        let time = civil::time(12, 13, 14, 15);
        let date_time = DateTime::from_parts(date, time);
        assert!(!Value::DateTime(date_time).is_null());
        assert!(!Value::DateTime(date_time).is_numeric());
        assert_eq!(
            Value::DateTime(date_time).to_formatted_string(&fmt),
            "2000-12-31T12:13:14.000000015"
        );
        assert_eq!(
            Value::DateTime(date_time).to_string(),
            "2000-12-31T12:13:14.000000015"
        );
        assert_eq!(
            json!(Value::DateTime(date_time)),
            json!("2000-12-31T12:13:14.000000015")
        );
    }

    #[test]
    fn test_uuid() -> Result<()> {
        let fmt = en_formatter();
        let uuid = "acf5b3e3-4099-4f34-81c7-5803cbc87a2d";
        assert!(!Value::Uuid(Uuid::from_str(uuid)?).is_null());
        assert!(!Value::Uuid(Uuid::from_str(uuid)?).is_numeric());
        assert_eq!(
            Value::Uuid(Uuid::from_str(uuid)?).to_formatted_string(&fmt),
            uuid
        );
        assert_eq!(Value::Uuid(Uuid::from_str(uuid)?).to_string(), uuid);
        assert_eq!(json!(Value::Uuid(Uuid::from_str(uuid)?)), json!(uuid));
        Ok(())
    }

    #[test]
    fn test_array() -> Result<()> {
        let fmt = en_formatter();
        let array = vec![
            Value::Null,
            Value::Bool(true),
            Value::I8(1),
            Value::I16(2),
            Value::I32(3),
            Value::I64(12345),
            Value::I128(128),
            Value::U8(5),
            Value::U16(6),
            Value::U32(7),
            Value::U64(8),
            Value::U128(128),
            Value::F32(9.1),
            Value::F64(10.42),
            Value::String("foo".to_string()),
            Value::Date(civil::date(2000, 12, 31)),
            Value::Time(civil::time(12, 13, 14, 15)),
            Value::DateTime(civil::datetime(2000, 12, 31, 12, 13, 14, 15)),
            Value::Uuid(Uuid::from_str("acf5b3e3-4099-4f34-81c7-5803cbc87a2d")?),
        ];
        assert_eq!(
            Value::Array(array.clone()).to_formatted_string(&fmt),
            "null, true, 1, 2, 3, 12,345, 128, 5, 6, 7, 8, 128, 9.1, 10.42, foo, 2000-12-31, 12:13:14.000000015, 2000-12-31T12:13:14.000000015, acf5b3e3-4099-4f34-81c7-5803cbc87a2d"
        );
        assert_eq!(
            Value::Array(array.clone()).to_string(),
            "null, true, 1, 2, 3, 12345, 128, 5, 6, 7, 8, 128, 9.1, 10.42, foo, 2000-12-31, 12:13:14.000000015, 2000-12-31T12:13:14.000000015, acf5b3e3-4099-4f34-81c7-5803cbc87a2d"
        );
        assert_eq!(json!(Value::Array(array.clone())), json!(array));
        Ok(())
    }

    #[test]
    fn test_map() {
        let fmt = en_formatter();
        let mut map = IndexMap::new();
        map.insert(Value::String("foo".to_string()), Value::I32(123));
        map.insert(Value::String("bar".to_string()), Value::I32(456));
        map.insert(Value::String("baz".to_string()), Value::I32(789));
        assert_eq!(
            "foo=123, bar=456, baz=789",
            Value::Map(map.clone()).to_formatted_string(&fmt)
        );
        assert_eq!(
            "foo=123, bar=456, baz=789",
            Value::Map(map.clone()).to_string()
        );
        assert_eq!(json!(Value::Map(map.clone())), json!(map.clone()));
    }

    #[test]
    fn test_from_option() {
        let value: Option<Value> = None;
        assert_eq!(Value::from(value), Value::Null);
    }

    #[test]
    fn test_from_bool() {
        assert_eq!(Value::from(true), Value::Bool(true));
    }

    #[test]
    fn test_from_vec_u8() {
        assert_eq!(Value::from(vec![42]), Value::Bytes(vec![42]));
    }

    #[test]
    fn test_from_i8() {
        assert_eq!(Value::from(i8::MIN), Value::I8(i8::MIN));
    }

    #[test]
    fn test_from_u8() {
        assert_eq!(Value::from(u8::MAX), Value::U8(u8::MAX));
    }

    #[test]
    fn test_from_i16() {
        assert_eq!(Value::from(i16::MIN), Value::I16(i16::MIN));
    }

    #[test]
    fn test_from_u16() {
        assert_eq!(Value::from(u16::MAX), Value::U16(u16::MAX));
    }

    #[test]
    fn test_from_i32() {
        assert_eq!(Value::from(i32::MIN), Value::I32(i32::MIN));
    }

    #[test]
    fn test_from_u32() {
        assert_eq!(Value::from(u32::MAX), Value::U32(u32::MAX));
    }

    #[test]
    fn test_from_i64() {
        assert_eq!(Value::from(i64::MIN), Value::I64(i64::MIN));
    }

    #[test]
    fn test_from_u64() {
        assert_eq!(Value::from(u64::MAX), Value::U64(u64::MAX));
    }

    #[test]
    fn test_from_isize() {
        assert_eq!(Value::from(isize::MIN), Value::I64(isize::MIN as i64));
    }

    #[test]
    fn test_from_usize() {
        assert_eq!(Value::from(usize::MAX), Value::U64(usize::MAX as u64));
    }

    #[test]
    fn test_from_i128() {
        assert_eq!(Value::from(i128::MIN), Value::I128(i128::MIN));
    }

    #[test]
    fn test_from_u128() {
        assert_eq!(Value::from(u128::MAX), Value::U128(u128::MAX));
    }

    #[test]
    fn test_from_f32() {
        assert_eq!(Value::from(42.1f32), Value::F32(42.1f32));
    }

    #[test]
    fn test_from_f64() {
        assert_eq!(Value::from(42.1f64), Value::F64(42.1f64));
    }

    #[test]
    fn test_from_str() {
        assert_eq!(Value::from("foo"), Value::String("foo".to_string()));
    }

    #[test]
    fn test_from_string() {
        assert_eq!(
            Value::from("foo".to_string()),
            Value::String("foo".to_string())
        );
    }

    #[test]
    fn test_from_decimal() {
        let decimal = Decimal::from_str("42.1").expect("Invalid decimal");
        assert_eq!(Value::from(decimal), Value::Decimal(decimal));
    }

    #[test]
    fn test_from_date() {
        let date = civil::date(2000, 12, 31);
        assert_eq!(Value::from(date), Value::Date(date));
    }

    #[test]
    fn test_from_time() {
        let time = civil::time(12, 13, 14, 15);
        assert_eq!(Value::from(time), Value::Time(time));
    }

    #[test]
    fn test_from_date_time() {
        let date_time = civil::datetime(2000, 12, 31, 12, 13, 14, 15);
        assert_eq!(Value::from(date_time), Value::DateTime(date_time));
    }

    #[test]
    fn test_from_uuid() -> Result<()> {
        let uuid = "acf5b3e3-4099-4f34-81c7-5803cbc87a2d";
        assert_eq!(
            Value::from(Uuid::from_str(uuid)?),
            Value::Uuid(Uuid::from_str(uuid)?)
        );
        Ok(())
    }

    #[cfg(feature = "json")]
    #[test]
    fn test_from_json() {
        let json = json!(
            {
                "null": null,
                "bool": true,
                "i64": -123,
                "u64": 123,
                "f64": 1.23,
                "string": "foo",
                "array": [true, 42],
                "map": {"key": "value"}
            }
        );
        let value = Value::from(json);
        let expected = Value::Map(
            vec![
                (Value::String("null".to_string()), Value::Null),
                (Value::String("bool".to_string()), Value::Bool(true)),
                (Value::String("i64".to_string()), Value::I64(-123)),
                (Value::String("u64".to_string()), Value::U64(123)),
                (Value::String("f64".to_string()), Value::F64(1.23)),
                (
                    Value::String("string".to_string()),
                    Value::String("foo".to_string()),
                ),
                (
                    Value::String("array".to_string()),
                    Value::Array(vec![Value::Bool(true), Value::U64(42)]),
                ),
                (
                    Value::String("map".to_string()),
                    Value::Map(
                        vec![(
                            Value::String("key".to_string()),
                            Value::String("value".to_string()),
                        )]
                        .into_iter()
                        .collect(),
                    ),
                ),
            ]
            .into_iter()
            .collect(),
        );
        assert_eq!(expected, value);
    }

    #[test]
    fn test_from_vec_value() {
        let array = vec![Value::Bool(true), Value::I8(42)];
        assert_eq!(Value::from(array.clone()), Value::Array(array));
    }

    #[test]
    fn test_from_index_map() {
        let mut map = IndexMap::new();
        map.insert(Value::String("foo".to_string()), Value::I32(123));
        assert_eq!(Value::from(map.clone()), Value::Map(map.clone()));
    }
}
