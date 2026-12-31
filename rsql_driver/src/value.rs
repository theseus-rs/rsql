use crate::error::{Error, Result as DriverResult};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use indexmap::IndexMap;
use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time};
use rust_decimal::Decimal;
use std::fmt;
use std::hash::{Hash, Hasher};
use uuid::Uuid;

#[cfg(feature = "format")]
use icu::calendar::Date as IcuDate;
#[cfg(feature = "format")]
use icu::datetime::DateTimeFormatter;
#[cfg(feature = "format")]
use icu::datetime::fieldsets;
#[cfg(feature = "format")]
use icu::decimal::DecimalFormatter;
#[cfg(feature = "format")]
use icu::decimal::input::Decimal as IcuDecimal;
#[cfg(feature = "format")]
use icu::decimal::options::DecimalFormatterOptions;
#[cfg(feature = "format")]
use icu::locale::{Locale as IcuLocale, locale};
#[cfg(feature = "format")]
use icu::time::{DateTime as IcuDateTime, Time as IcuTime};
#[cfg(feature = "format")]
use jiff_icu::ConvertFrom;
#[cfg(feature = "format")]
use std::cell::OnceCell;
#[cfg(feature = "format")]
use std::str::FromStr;

#[cfg(feature = "serde")]
use serde::{Serialize, Serializer};

/// Caches ICU formatters for a given locale to avoid repeated construction.
#[cfg(feature = "format")]
#[derive(Debug)]
pub struct ValueFormatter {
    locale_name: String,
    icu_locale: IcuLocale,
    decimal_formatter: DecimalFormatter,
    date_formatter: OnceCell<Option<DateTimeFormatter<fieldsets::YMD>>>,
    time_formatter: OnceCell<Option<DateTimeFormatter<fieldsets::T>>>,
    datetime_formatter: OnceCell<Option<DateTimeFormatter<fieldsets::YMDT>>>,
}

#[cfg(feature = "format")]
impl ValueFormatter {
    /// Create a new `ValueFormatter` for the given locale string (e.g. `"en"`, `"de"`, `"fr"`).
    /// Falls back to `"en"` if the locale cannot be parsed.
    ///
    /// Date/time/datetime ICU formatters are initialized lazily on first use so queries without
    /// temporal formatting avoid constructing unused calendar/time tables.
    ///
    /// # Errors
    /// Returns an error if ICU cannot construct a decimal formatter for the locale.
    pub fn new(locale: &str) -> DriverResult<Self> {
        let icu_locale = IcuLocale::from_str(locale).unwrap_or(locale!("en"));
        let locale_name = locale.to_string();

        let decimal_formatter =
            DecimalFormatter::try_new((&icu_locale).into(), DecimalFormatterOptions::default())
                .map_err(Error::conversion_from)?;

        Ok(Self {
            locale_name,
            icu_locale,
            decimal_formatter,
            date_formatter: OnceCell::new(),
            time_formatter: OnceCell::new(),
            datetime_formatter: OnceCell::new(),
        })
    }

    /// Create a lightweight `ValueFormatter` that only initializes the integer decimal formatter.
    ///
    /// # Errors
    /// Returns an error if ICU cannot construct a decimal formatter for the locale.
    pub fn integer_only(locale: &str) -> DriverResult<Self> {
        Self::new(locale)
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

    /// Write a formatted integer directly into `out` without allocating an intermediate `String`.
    ///
    /// # Errors
    /// Returns `fmt::Error` if writing to `out` fails.
    pub fn write_integer<T: Into<IcuDecimal>>(
        &self,
        value: T,
        out: &mut impl fmt::Write,
    ) -> fmt::Result {
        write!(out, "{}", self.decimal_formatter.format(&value.into()))
    }

    /// Format a jiff `Date` using the cached date formatter.
    #[must_use]
    pub fn format_date(&self, value: &Date) -> String {
        let formatter = self.date_formatter.get_or_init(|| {
            DateTimeFormatter::try_new((&self.icu_locale).into(), fieldsets::YMD::medium()).ok()
        });
        if let Some(formatter) = formatter {
            let icu_date = IcuDate::convert_from(*value);
            formatter.format(&icu_date).to_string()
        } else {
            value.to_string()
        }
    }

    /// Format a jiff `Time` using the cached time formatter.
    #[must_use]
    pub fn format_time(&self, value: &Time) -> String {
        let formatter = self.time_formatter.get_or_init(|| {
            DateTimeFormatter::try_new((&self.icu_locale).into(), fieldsets::T::medium()).ok()
        });
        if let Some(formatter) = formatter {
            let icu_time = IcuTime::convert_from(*value);
            formatter.format(&icu_time).to_string()
        } else {
            value.to_string()
        }
    }

    /// Format a jiff `DateTime` using the cached datetime formatter.
    #[must_use]
    pub fn format_datetime(&self, value: &DateTime) -> String {
        let formatter = self.datetime_formatter.get_or_init(|| {
            DateTimeFormatter::try_new((&self.icu_locale).into(), fieldsets::YMDT::medium()).ok()
        });
        if let Some(formatter) = formatter {
            let icu_dt = IcuDateTime::convert_from(*value);
            formatter.format(&icu_dt).to_string()
        } else {
            value.to_string()
        }
    }

    /// Write a locale-formatted [`ValueRef`] directly into `out`.
    ///
    /// # Errors
    /// Returns `fmt::Error` if writing to `out` fails.
    pub fn write_value_ref(&self, value: &ValueRef<'_>, out: &mut impl fmt::Write) -> fmt::Result {
        match value {
            ValueRef::Null => out.write_str("null"),
            ValueRef::Bool(v) => out.write_str(if *v { "true" } else { "false" }),
            ValueRef::Bytes(bytes) => write_base64(bytes, out),
            ValueRef::I8(v) => self.write_integer(*v, out),
            ValueRef::I16(v) => self.write_integer(*v, out),
            ValueRef::I32(v) => self.write_integer(*v, out),
            ValueRef::I64(v) => self.write_integer(*v, out),
            ValueRef::I128(v) => self.write_integer(*v, out),
            ValueRef::U8(v) => self.write_integer(*v, out),
            ValueRef::U16(v) => self.write_integer(*v, out),
            ValueRef::U32(v) => self.write_integer(*v, out),
            ValueRef::U64(v) => self.write_integer(*v, out),
            ValueRef::U128(v) => self.write_integer(*v, out),
            ValueRef::F32(v) => write_f32(*v, out),
            ValueRef::F64(v) => write_f64(*v, out),
            ValueRef::Str(v) | ValueRef::Json(v) => out.write_str(v),
            ValueRef::Decimal(v) => write_decimal(*v, out),
            ValueRef::Date(v) => write_date(*v, out),
            ValueRef::Time(v) => write_time(*v, out),
            ValueRef::DateTime(v) => write_datetime(*v, out),
            ValueRef::Timestamp(v) => write!(out, "{v}"),
            ValueRef::Uuid(v) => {
                let mut buf = Uuid::encode_buffer();
                out.write_str(v.hyphenated().encode_lower(&mut buf))
            }
            ValueRef::Array(items) => {
                let locale = self.locale_name();
                let list_delimiter = t!("list_delimiter", locale = locale);
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.write_str(list_delimiter.as_ref())?;
                    }
                    self.write_value_ref(&item.as_ref(), out)?;
                }
                Ok(())
            }
            ValueRef::Map(entries) => {
                let locale = self.locale_name();
                let key_value_delimiter = t!("key_value_delimiter", locale = locale);
                let list_delimiter = t!("list_delimiter", locale = locale);
                for (index, (key, val)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.write_str(list_delimiter.as_ref())?;
                    }
                    self.write_value_ref(&key.as_ref(), out)?;
                    out.write_str(key_value_delimiter.as_ref())?;
                    self.write_value_ref(&val.as_ref(), out)?;
                }
                Ok(())
            }
        }
    }

    /// Format a [`ValueRef`] as a locale-aware `String`.
    #[must_use]
    pub fn format_value_ref(&self, value: &ValueRef<'_>) -> String {
        if let ValueRef::Str(s) | ValueRef::Json(s) = value {
            return (*s).to_string();
        }
        let mut out = String::new();
        self.write_value_ref(value, &mut out).unwrap_or_default();
        out
    }
}

/// A compact, owned typed value stored in a query result cell or parameter list.
///
/// `Value::Map` is heap-boxed so that `size_of::<Value>()` stays at 32 bytes (down from 80 bytes).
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
    /// Timezone-aware UTC instant (e.g. PostgreSQL `TIMESTAMPTZ`, MySQL `TIMESTAMP`, SQL Server `DATETIMEOFFSET`).
    Timestamp(Timestamp),
    /// Universally unique identifier (UUID).
    Uuid(Uuid),
    /// Ordered list of values.
    Array(Vec<Self>),
    /// Ordered map of key-value pairs (boxed to keep `Value` compact).
    Map(Box<IndexMap<Self, Self>>),
}

// Compile-time guarantee that `Value` stays compact (<= 32 bytes on 64-bit targets).
const _: () = assert!(size_of::<Value>() <= 32);

/// Zero-copy, trivially copyable borrowed view of a SQL cell value or parameter.
///
/// Strings (`&'a str`), binary payloads (`&'a [u8]`), arrays (`&'a [Value]`), and maps
/// (`&'a IndexMap<Value, Value>`) borrow directly from the driver's row or chunk buffer without
/// allocation or drop glue.
#[derive(Clone, Copy, Debug)]
pub enum ValueRef<'a> {
    /// SQL `NULL` value.
    Null,
    /// Boolean value.
    Bool(bool),
    /// Borrowed binary byte slice.
    Bytes(&'a [u8]),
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
    /// Borrowed UTF-8 string slice.
    Str(&'a str),
    /// Borrowed raw UTF-8 JSON document or fragment (zero-copy passthrough).
    ///
    /// Note: [`ValueRef::to_owned`] parses this JSON into a structured [`Value`] when the `json`
    /// feature is enabled (falling back to [`Value::String`] on invalid JSON or when `json` is
    /// disabled); a JSON `null` literal therefore materializes to [`Value::Null`] when owned even
    /// though `ValueRef::Json("null").is_null()` is `false` (it represents a non-NULL SQL cell).
    Json(&'a str),
    /// Fixed-point decimal number.
    Decimal(Decimal),
    /// Calendar date without a time component.
    Date(Date),
    /// Wall-clock time without a date component.
    Time(Time),
    /// Civil date and time without a time zone.
    DateTime(DateTime),
    /// Timezone-aware UTC instant.
    Timestamp(Timestamp),
    /// Universally unique identifier (UUID).
    Uuid(Uuid),
    /// Zero-copy borrowed array slice.
    Array(&'a [Value]),
    /// Zero-copy borrowed map reference.
    Map(&'a IndexMap<Value, Value>),
}

// Compile-time guarantees that `ValueRef` stays compact (<= 32 bytes) and has zero drop glue.
const _: () = assert!(size_of::<ValueRef<'_>>() <= 32);
const _: () = assert!(!std::mem::needs_drop::<ValueRef<'_>>());

impl<'a> ValueRef<'a> {
    /// Returns `true` if this value is [`ValueRef::Null`].
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Returns `true` if this value is an integer, floating-point, or decimal number.
    #[must_use]
    pub const fn is_numeric(&self) -> bool {
        matches!(
            self,
            Self::I8(_)
                | Self::I16(_)
                | Self::I32(_)
                | Self::I64(_)
                | Self::I128(_)
                | Self::U8(_)
                | Self::U16(_)
                | Self::U32(_)
                | Self::U64(_)
                | Self::U128(_)
                | Self::F32(_)
                | Self::F64(_)
                | Self::Decimal(_)
        )
    }

    /// Returns the borrowed string slice if this is [`ValueRef::Str`] or [`ValueRef::Json`].
    #[must_use]
    pub const fn as_str(&self) -> Option<&'a str> {
        match self {
            Self::Str(s) | Self::Json(s) => Some(s),
            _ => None,
        }
    }

    /// Returns the borrowed raw JSON string slice if this is [`ValueRef::Json`].
    #[must_use]
    pub const fn as_json(&self) -> Option<&'a str> {
        match self {
            Self::Json(s) => Some(s),
            _ => None,
        }
    }

    /// Returns the borrowed byte slice if this is [`ValueRef::Bytes`].
    #[must_use]
    pub const fn as_bytes(&self) -> Option<&'a [u8]> {
        match self {
            Self::Bytes(b) => Some(b),
            _ => None,
        }
    }

    /// Returns a boolean if this is [`ValueRef::Bool`].
    #[must_use]
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Returns an `i64` if this value fits losslessly into `i64`.
    #[must_use]
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::I8(v) => Some(i64::from(*v)),
            Self::I16(v) => Some(i64::from(*v)),
            Self::I32(v) => Some(i64::from(*v)),
            Self::I64(v) => Some(*v),
            Self::U8(v) => Some(i64::from(*v)),
            Self::U16(v) => Some(i64::from(*v)),
            Self::U32(v) => Some(i64::from(*v)),
            Self::U64(v) => i64::try_from(*v).ok(),
            Self::I128(v) => i64::try_from(*v).ok(),
            Self::U128(v) => i64::try_from(*v).ok(),
            _ => None,
        }
    }

    /// Returns an `f64` if this value is floating-point or a small integer.
    #[must_use]
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::F32(v) => Some(f64::from(*v)),
            Self::F64(v) => Some(*v),
            Self::I8(v) => Some(f64::from(*v)),
            Self::I16(v) => Some(f64::from(*v)),
            Self::I32(v) => Some(f64::from(*v)),
            Self::U8(v) => Some(f64::from(*v)),
            Self::U16(v) => Some(f64::from(*v)),
            Self::U32(v) => Some(f64::from(*v)),
            _ => None,
        }
    }

    /// Returns the timezone-aware instant if this is [`ValueRef::Timestamp`].
    #[must_use]
    pub const fn as_timestamp(&self) -> Option<Timestamp> {
        match self {
            Self::Timestamp(ts) => Some(*ts),
            _ => None,
        }
    }

    /// Returns the borrowed array slice if this is [`ValueRef::Array`].
    #[must_use]
    pub const fn as_array(&self) -> Option<&'a [Value]> {
        match self {
            Self::Array(items) => Some(items),
            _ => None,
        }
    }

    /// Returns the borrowed map reference if this is [`ValueRef::Map`].
    #[must_use]
    pub const fn as_map(&self) -> Option<&'a IndexMap<Value, Value>> {
        match self {
            Self::Map(map) => Some(map),
            _ => None,
        }
    }

    /// Converts this borrowed view into an owned [`Value`].
    #[must_use]
    pub fn to_owned(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(v) => Value::Bool(*v),
            Self::Bytes(v) => Value::Bytes((*v).to_vec()),
            Self::I8(v) => Value::I8(*v),
            Self::I16(v) => Value::I16(*v),
            Self::I32(v) => Value::I32(*v),
            Self::I64(v) => Value::I64(*v),
            Self::I128(v) => Value::I128(*v),
            Self::U8(v) => Value::U8(*v),
            Self::U16(v) => Value::U16(*v),
            Self::U32(v) => Value::U32(*v),
            Self::U64(v) => Value::U64(*v),
            Self::U128(v) => Value::U128(*v),
            Self::F32(v) => Value::F32(*v),
            Self::F64(v) => Value::F64(*v),
            Self::Str(v) => Value::String((*v).to_string()),
            Self::Json(v) => {
                #[cfg(feature = "json")]
                {
                    serde_json::from_str::<serde_json::Value>(v)
                        .map_or_else(|_| Value::String((*v).to_string()), Value::from)
                }
                #[cfg(not(feature = "json"))]
                {
                    Value::String((*v).to_string())
                }
            }
            Self::Decimal(v) => Value::Decimal(*v),
            Self::Date(v) => Value::Date(*v),
            Self::Time(v) => Value::Time(*v),
            Self::DateTime(v) => Value::DateTime(*v),
            Self::Timestamp(v) => Value::Timestamp(*v),
            Self::Uuid(v) => Value::Uuid(*v),
            Self::Array(v) => Value::Array((*v).to_vec()),
            Self::Map(v) => Value::Map(Box::new((*v).clone())),
        }
    }

    /// Consumes this view into an owned [`Value`].
    #[must_use]
    pub fn into_owned(self) -> Value {
        self.to_owned()
    }

    /// Formats this value as a locale-aware string using the given [`ValueFormatter`].
    #[cfg(feature = "format")]
    #[must_use]
    pub fn to_formatted_string(&self, formatter: &ValueFormatter) -> String {
        formatter.format_value_ref(self)
    }

    /// Writes this value's unlocalized display representation directly into `out`.
    ///
    /// # Errors
    /// Returns `fmt::Error` if writing fails.
    pub fn write_display(&self, out: &mut impl fmt::Write) -> fmt::Result {
        match self {
            Self::Null => out.write_str("null"),
            Self::Bool(v) => out.write_str(if *v { "true" } else { "false" }),
            Self::Bytes(bytes) => write_base64(bytes, out),
            Self::I8(v) => write_int(*v, out),
            Self::I16(v) => write_int(*v, out),
            Self::I32(v) => write_int(*v, out),
            Self::I64(v) => write_int(*v, out),
            Self::I128(v) => write_int(*v, out),
            Self::U8(v) => write_int(*v, out),
            Self::U16(v) => write_int(*v, out),
            Self::U32(v) => write_int(*v, out),
            Self::U64(v) => write_int(*v, out),
            Self::U128(v) => write_int(*v, out),
            Self::F32(v) => write_f32(*v, out),
            Self::F64(v) => write_f64(*v, out),
            Self::Str(v) | Self::Json(v) => out.write_str(v),
            Self::Decimal(v) => write_decimal(*v, out),
            Self::Date(v) => write_date(*v, out),
            Self::Time(v) => write_time(*v, out),
            Self::DateTime(v) => write_datetime(*v, out),
            Self::Timestamp(v) => write!(out, "{v}"),
            Self::Uuid(v) => {
                let mut buf = Uuid::encode_buffer();
                out.write_str(v.hyphenated().encode_lower(&mut buf))
            }
            Self::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.write_str(", ")?;
                    }
                    item.as_ref().write_display(out)?;
                }
                Ok(())
            }
            Self::Map(entries) => {
                for (index, (key, val)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.write_str(", ")?;
                    }
                    key.as_ref().write_display(out)?;
                    out.write_char('=')?;
                    val.as_ref().write_display(out)?;
                }
                Ok(())
            }
        }
    }
}

impl fmt::Display for ValueRef<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write_display(f)
    }
}

#[inline]
fn canonical_f32_bits(value: f32) -> u32 {
    if value.is_nan() {
        f32::NAN.to_bits()
    } else if value == 0.0 {
        0.0f32.to_bits()
    } else {
        value.to_bits()
    }
}

#[inline]
fn canonical_f64_bits(value: f64) -> u64 {
    if value.is_nan() {
        f64::NAN.to_bits()
    } else if value == 0.0 {
        0.0f64.to_bits()
    } else {
        value.to_bits()
    }
}

impl Eq for ValueRef<'_> {}

impl PartialEq for ValueRef<'_> {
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
            (Self::F32(a), Self::F32(b)) => canonical_f32_bits(*a) == canonical_f32_bits(*b),
            (Self::F64(a), Self::F64(b)) => canonical_f64_bits(*a) == canonical_f64_bits(*b),
            (Self::Str(a), Self::Str(b)) | (Self::Json(a), Self::Json(b)) => a == b,
            (Self::Decimal(a), Self::Decimal(b)) => a == b,
            (Self::Date(a), Self::Date(b)) => a == b,
            (Self::Time(a), Self::Time(b)) => a == b,
            (Self::DateTime(a), Self::DateTime(b)) => a == b,
            (Self::Timestamp(a), Self::Timestamp(b)) => a == b,
            (Self::Uuid(a), Self::Uuid(b)) => a == b,
            (Self::Array(a), Self::Array(b)) => a == b,
            (Self::Map(a), Self::Map(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b.iter())
                        .all(|((ak, av), (bk, bv))| ak == bk && av == bv)
            }
            _ => false,
        }
    }
}

impl Hash for ValueRef<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match self {
            Self::Null => {}
            Self::Bool(v) => v.hash(state),
            Self::Bytes(v) => v.hash(state),
            Self::I8(v) => v.hash(state),
            Self::I16(v) => v.hash(state),
            Self::I32(v) => v.hash(state),
            Self::I64(v) => v.hash(state),
            Self::I128(v) => v.hash(state),
            Self::U8(v) => v.hash(state),
            Self::U16(v) => v.hash(state),
            Self::U32(v) => v.hash(state),
            Self::U64(v) => v.hash(state),
            Self::U128(v) => v.hash(state),
            Self::F32(v) => canonical_f32_bits(*v).hash(state),
            Self::F64(v) => canonical_f64_bits(*v).hash(state),
            Self::Str(v) | Self::Json(v) => v.hash(state),
            Self::Decimal(v) => v.hash(state),
            Self::Date(v) => v.hash(state),
            Self::Time(v) => v.hash(state),
            Self::DateTime(v) => v.hash(state),
            Self::Timestamp(v) => v.hash(state),
            Self::Uuid(v) => v.hash(state),
            Self::Array(v) => v.hash(state),
            Self::Map(v) => {
                for (k, val) in *v {
                    k.hash(state);
                    val.hash(state);
                }
            }
        }
    }
}

#[cfg(feature = "serde")]
impl Serialize for ValueRef<'_> {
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
            Self::I128(value) => {
                let mut buf = itoa::Buffer::new();
                serializer.serialize_str(buf.format(*value))
            }
            Self::U8(value) => serializer.serialize_u8(*value),
            Self::U16(value) => serializer.serialize_u16(*value),
            Self::U32(value) => serializer.serialize_u32(*value),
            Self::U64(value) => serializer.serialize_u64(*value),
            Self::U128(value) => {
                let mut buf = itoa::Buffer::new();
                serializer.serialize_str(buf.format(*value))
            }
            Self::F32(value) => serializer.serialize_f32(*value),
            Self::F64(value) => serializer.serialize_f64(*value),
            Self::Str(value) => serializer.serialize_str(value),
            Self::Json(raw) => {
                #[cfg(feature = "json")]
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw) {
                    return parsed.serialize(serializer);
                }
                serializer.serialize_str(raw)
            }
            Self::Decimal(value) => {
                let mut buf = [0u8; 40];
                serializer.serialize_str(format_decimal(*value, &mut buf))
            }
            Self::Date(value) => {
                let mut buf = [0u8; 10];
                if let Some(formatted) = format_date(*value, &mut buf) {
                    serializer.serialize_str(formatted)
                } else {
                    serializer.collect_str(value)
                }
            }
            Self::Time(value) => {
                let mut buf = [0u8; 18];
                serializer.serialize_str(format_time(*value, &mut buf))
            }
            Self::DateTime(value) => {
                let mut buf = [0u8; 32];
                if let Some(formatted) = format_datetime(*value, &mut buf) {
                    serializer.serialize_str(formatted)
                } else {
                    serializer.collect_str(value)
                }
            }
            Self::Timestamp(value) => serializer.collect_str(value),
            Self::Uuid(value) => {
                let mut buf = Uuid::encode_buffer();
                serializer.serialize_str(value.hyphenated().encode_lower(&mut buf))
            }
            Self::Array(value) => (*value).serialize(serializer),
            Self::Map(value) => (*value).serialize(serializer),
        }
    }
}

impl Value {
    /// Creates a boxed [`Value::Map`] from an [`IndexMap`].
    #[must_use]
    pub fn map(map: IndexMap<Self, Self>) -> Self {
        Self::Map(Box::new(map))
    }

    /// Borrows this owned [`Value`] as a zero-copy [`ValueRef`].
    #[must_use]
    pub fn as_ref(&self) -> ValueRef<'_> {
        match self {
            Self::Null => ValueRef::Null,
            Self::Bool(v) => ValueRef::Bool(*v),
            Self::Bytes(v) => ValueRef::Bytes(v.as_slice()),
            Self::I8(v) => ValueRef::I8(*v),
            Self::I16(v) => ValueRef::I16(*v),
            Self::I32(v) => ValueRef::I32(*v),
            Self::I64(v) => ValueRef::I64(*v),
            Self::I128(v) => ValueRef::I128(*v),
            Self::U8(v) => ValueRef::U8(*v),
            Self::U16(v) => ValueRef::U16(*v),
            Self::U32(v) => ValueRef::U32(*v),
            Self::U64(v) => ValueRef::U64(*v),
            Self::U128(v) => ValueRef::U128(*v),
            Self::F32(v) => ValueRef::F32(*v),
            Self::F64(v) => ValueRef::F64(*v),
            Self::String(v) => ValueRef::Str(v.as_str()),
            Self::Decimal(v) => ValueRef::Decimal(*v),
            Self::Date(v) => ValueRef::Date(*v),
            Self::Time(v) => ValueRef::Time(*v),
            Self::DateTime(v) => ValueRef::DateTime(*v),
            Self::Timestamp(v) => ValueRef::Timestamp(*v),
            Self::Uuid(v) => ValueRef::Uuid(*v),
            Self::Array(v) => ValueRef::Array(v.as_slice()),
            Self::Map(v) => ValueRef::Map(v.as_ref()),
        }
    }

    /// Formats this value as a locale-aware string using the given [`ValueFormatter`].
    #[cfg(feature = "format")]
    #[must_use]
    pub fn to_formatted_string(&self, formatter: &ValueFormatter) -> String {
        formatter.format_value_ref(&self.as_ref())
    }

    /// Returns `true` if this value is [`Value::Null`].
    #[must_use]
    pub const fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// Returns `true` if this value is an integer, floating-point, or decimal number.
    #[must_use]
    pub const fn is_numeric(&self) -> bool {
        matches!(
            self,
            Self::I8(_)
                | Self::I16(_)
                | Self::I32(_)
                | Self::I64(_)
                | Self::I128(_)
                | Self::U8(_)
                | Self::U16(_)
                | Self::U32(_)
                | Self::U64(_)
                | Self::U128(_)
                | Self::F32(_)
                | Self::F64(_)
                | Self::Decimal(_)
        )
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.as_ref().write_display(f)
    }
}

impl Eq for Value {}

impl Hash for Value {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_ref().hash(state);
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.as_ref() == other.as_ref()
    }
}

#[cfg(feature = "serde")]
impl Serialize for Value {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        self.as_ref().serialize(serializer)
    }
}

fn write_int<T: itoa::Integer>(value: T, out: &mut impl fmt::Write) -> fmt::Result {
    let mut buf = itoa::Buffer::new();
    out.write_str(buf.format(value))
}

fn write_f32(value: f32, out: &mut impl fmt::Write) -> fmt::Result {
    if value.is_finite() {
        let mut buf = ryu::Buffer::new();
        let formatted = buf.format_finite(value);
        if formatted.contains(['e', 'E']) {
            return write!(out, "{value}");
        }
        // Match Rust's Display for whole-number floats (`1.0` -> `"1"`, `1.25` -> `"1.25"`).
        out.write_str(formatted.strip_suffix(".0").unwrap_or(formatted))
    } else {
        write!(out, "{value}")
    }
}

fn write_f64(value: f64, out: &mut impl fmt::Write) -> fmt::Result {
    if value.is_finite() {
        let mut buf = ryu::Buffer::new();
        let formatted = buf.format_finite(value);
        if formatted.contains(['e', 'E']) {
            return write!(out, "{value}");
        }
        out.write_str(formatted.strip_suffix(".0").unwrap_or(formatted))
    } else {
        write!(out, "{value}")
    }
}

#[inline]
const fn two_digits(n: u8) -> [u8; 2] {
    [b'0' + (n / 10), b'0' + (n % 10)]
}

#[inline]
fn push_byte(buf: &mut [u8], pos: &mut usize, byte: u8) {
    if let Some(slot) = buf.get_mut(*pos) {
        *slot = byte;
        *pos += 1;
    }
}

#[inline]
fn push_slice(buf: &mut [u8], pos: &mut usize, src: &[u8]) {
    let end = *pos + src.len();
    if let Some(dst) = buf.get_mut(*pos..end) {
        dst.copy_from_slice(src);
        *pos = end;
    }
}

/// Formats a [`Decimal`] into a caller-provided stack buffer with zero heap allocation,
/// matching [`std::fmt::Display`] identically (including sign and trailing fractional zeros).
#[must_use]
pub fn format_decimal(value: Decimal, buf: &mut [u8; 40]) -> &str {
    let mut pos = 0usize;
    if value.is_sign_negative() {
        push_byte(buf, &mut pos, b'-');
    }
    let abs = value.mantissa().unsigned_abs();
    let scale = value.scale() as usize;
    let mut ibuf = itoa::Buffer::new();
    let digits = ibuf.format(abs).as_bytes();

    if scale == 0 {
        push_slice(buf, &mut pos, digits);
    } else if digits.len() <= scale {
        push_slice(buf, &mut pos, b"0.");
        let zeros = scale - digits.len();
        let end = pos + zeros;
        // The decimal scale is at most 28, well within the 40-byte buffer.
        let (_, rest) = buf.split_at_mut(pos);
        rest.split_at_mut(zeros).0.fill(b'0');
        pos = end;
        push_slice(buf, &mut pos, digits);
    } else {
        let split = digits.len() - scale;
        let (int_part, frac_part) = digits.split_at(split);
        push_slice(buf, &mut pos, int_part);
        push_byte(buf, &mut pos, b'.');
        push_slice(buf, &mut pos, frac_part);
    }

    buf.get(..pos)
        .and_then(|slice| std::str::from_utf8(slice).ok())
        .unwrap_or_default()
}

/// Writes a [`Decimal`] directly into `out` via stack formatting.
///
/// # Errors
/// Returns `fmt::Error` if writing to `out` fails.
#[inline]
pub fn write_decimal(value: Decimal, out: &mut impl fmt::Write) -> fmt::Result {
    let mut buf = [0u8; 40];
    out.write_str(format_decimal(value, &mut buf))
}

#[inline]
fn write_date_into(value: Date, buf: &mut [u8], pos: &mut usize) -> Option<()> {
    let year = value.year();
    if !(0..=9999).contains(&year) {
        return None;
    }
    let y = year.cast_unsigned();
    let m = value.month().cast_unsigned();
    let d = value.day().cast_unsigned();
    let hi = two_digits(u8::try_from(y / 100).ok()?);
    let lo = two_digits(u8::try_from(y % 100).ok()?);
    let mo = two_digits(m);
    let da = two_digits(d);
    push_slice(
        buf,
        pos,
        &[
            hi[0], hi[1], lo[0], lo[1], b'-', mo[0], mo[1], b'-', da[0], da[1],
        ],
    );
    Some(())
}

/// Formats a civil [`Date`] (`YYYY-MM-DD`) into a stack buffer for years in `0..=9999`.
///
/// Returns `None` for negative years or years `> 9999` so callers can fall back to `Display`.
#[must_use]
pub fn format_date(value: Date, buf: &mut [u8; 10]) -> Option<&str> {
    let mut pos = 0usize;
    write_date_into(value, buf, &mut pos)?;
    std::str::from_utf8(buf).ok()
}

/// Writes a civil [`Date`] directly into `out` via stack formatting.
///
/// # Errors
/// Returns `fmt::Error` if writing to `out` fails.
#[inline]
pub fn write_date(value: Date, out: &mut impl fmt::Write) -> fmt::Result {
    let mut buf = [0u8; 10];
    if let Some(formatted) = format_date(value, &mut buf) {
        out.write_str(formatted)
    } else {
        write!(out, "{value}")
    }
}

#[inline]
fn write_time_into(value: Time, buf: &mut [u8], pos: &mut usize) {
    let h = two_digits(value.hour().cast_unsigned());
    let m = two_digits(value.minute().cast_unsigned());
    let s = two_digits(value.second().cast_unsigned());
    push_slice(buf, pos, &[h[0], h[1], b':', m[0], m[1], b':', s[0], s[1]]);

    let subsec = value.subsec_nanosecond();
    if subsec > 0 {
        let n = subsec.cast_unsigned();
        let d0 = u8::try_from(n / 100_000_000).unwrap_or(0);
        let d1 = u8::try_from((n / 10_000_000) % 10).unwrap_or(0);
        let d2 = u8::try_from((n / 1_000_000) % 10).unwrap_or(0);
        let d3 = u8::try_from((n / 100_000) % 10).unwrap_or(0);
        let d4 = u8::try_from((n / 10_000) % 10).unwrap_or(0);
        let d5 = u8::try_from((n / 1_000) % 10).unwrap_or(0);
        let d6 = u8::try_from((n / 100) % 10).unwrap_or(0);
        let d7 = u8::try_from((n / 10) % 10).unwrap_or(0);
        let d8 = u8::try_from(n % 10).unwrap_or(0);
        let frac = [
            b'.',
            b'0' + d0,
            b'0' + d1,
            b'0' + d2,
            b'0' + d3,
            b'0' + d4,
            b'0' + d5,
            b'0' + d6,
            b'0' + d7,
            b'0' + d8,
        ];
        let mut frac_len = 10usize;
        while frac_len > 2 && frac.get(frac_len - 1) == Some(&b'0') {
            frac_len -= 1;
        }
        push_slice(buf, pos, frac.split_at(frac_len).0);
    }
}

/// Formats a civil [`Time`] (`HH:MM:SS[.subsec]`) into a caller-provided stack buffer with zero
/// heap allocation, matching [`std::fmt::Display`] identically.
#[must_use]
pub fn format_time(value: Time, buf: &mut [u8; 18]) -> &str {
    let mut pos = 0usize;
    write_time_into(value, buf, &mut pos);
    buf.get(..pos)
        .and_then(|slice| std::str::from_utf8(slice).ok())
        .unwrap_or_default()
}

/// Writes a civil [`Time`] directly into `out` via stack formatting.
///
/// # Errors
/// Returns `fmt::Error` if writing to `out` fails.
#[inline]
pub fn write_time(value: Time, out: &mut impl fmt::Write) -> fmt::Result {
    let mut buf = [0u8; 18];
    out.write_str(format_time(value, &mut buf))
}

/// Formats a civil [`DateTime`] (`YYYY-MM-DDTHH:MM:SS[.subsec]`) into a stack buffer for years in
/// `0..=9999`.
///
/// Returns `None` for negative years or years `> 9999` so callers can fall back to `Display`.
#[must_use]
pub fn format_datetime(value: DateTime, buf: &mut [u8; 32]) -> Option<&str> {
    let mut pos = 0usize;
    write_date_into(value.date(), buf, &mut pos)?;
    push_byte(buf, &mut pos, b'T');
    write_time_into(value.time(), buf, &mut pos);
    let slice = buf.get(..pos)?;
    std::str::from_utf8(slice).ok()
}

/// Writes a civil [`DateTime`] directly into `out` via stack formatting.
///
/// # Errors
/// Returns `fmt::Error` if writing to `out` fails.
#[inline]
pub fn write_datetime(value: DateTime, out: &mut impl fmt::Write) -> fmt::Result {
    let mut buf = [0u8; 32];
    if let Some(formatted) = format_datetime(value, &mut buf) {
        out.write_str(formatted)
    } else {
        write!(out, "{value}")
    }
}

/// Encodes `bytes` as standard base64 directly into `out` in small stack chunks (zero heap alloc).
///
/// # Errors
/// Returns `fmt::Error` if writing to `out` fails.
pub fn write_base64(bytes: &[u8], out: &mut impl fmt::Write) -> fmt::Result {
    // Process in multiples of 3 bytes (48 bytes -> 64 base64 chars) so chunks align cleanly.
    const CHUNK_IN: usize = 48;
    const CHUNK_OUT: usize = 64;
    let mut encoded = [0u8; CHUNK_OUT];
    for chunk in bytes.chunks(CHUNK_IN) {
        let len = STANDARD
            .encode_slice(chunk, &mut encoded)
            .or(Err(fmt::Error))?;
        let slice = encoded.get(..len).ok_or(fmt::Error)?;
        let text = std::str::from_utf8(slice).map_err(|_err| fmt::Error)?;
        out.write_str(text)?;
    }
    Ok(())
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

impl From<Timestamp> for Value {
    fn from(value: Timestamp) -> Self {
        Self::Timestamp(value)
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
                } else {
                    value.as_f64().map_or(Self::Null, Self::F64)
                }
            }
            serde_json::Value::String(value) => Self::String(value),
            serde_json::Value::Array(value) => {
                let mut values = Vec::with_capacity(value.len());
                values.extend(value.into_iter().map(Self::from));
                Self::Array(values)
            }
            serde_json::Value::Object(value) => {
                let mut map = IndexMap::with_capacity(value.len());
                for (key, val) in value {
                    map.insert(Self::String(key), Self::from(val));
                }
                Self::Map(Box::new(map))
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
        Self::Map(Box::new(value))
    }
}

impl<'a> From<ValueRef<'a>> for Value {
    fn from(value: ValueRef<'a>) -> Self {
        value.into_owned()
    }
}

/// Converts a [`jiff::Timestamp`] into non-negative `(seconds, subsec_nanos)` pairs suitable for
/// `chrono::DateTime::from_timestamp` and similar UTC epoch APIs.
///
/// Handles pre-1970 timestamps where [`jiff::Timestamp::subsec_nanosecond`] is negative by
/// borrowing one second (`secs - 1`) and normalizing nanoseconds into `0..1_000_000_000`.
///
/// # Errors
///
/// Returns [`ErrorKind::ConversionError`](crate::ErrorKind::ConversionError) if `seconds` would
/// underflow `i64::MIN` or if the normalized nanosecond component is out of range.
pub fn timestamp_to_utc_secs_and_nanos(ts: Timestamp) -> DriverResult<(i64, u32)> {
    let subsec = ts.subsec_nanosecond();
    if subsec < 0 {
        let secs = ts
            .as_second()
            .checked_sub(1)
            .ok_or_else(|| Error::conversion(format!("timestamp out of range: {ts}")))?;
        let nanos = u32::try_from(1_000_000_000i32 + subsec)
            .map_err(|error| Error::conversion(format!("invalid timestamp nanos: {error}")))?;
        Ok((secs, nanos))
    } else {
        let nanos = u32::try_from(subsec)
            .map_err(|error| Error::conversion(format!("invalid timestamp nanos: {error}")))?;
        Ok((ts.as_second(), nanos))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil;
    use std::str::FromStr;

    type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[test]
    fn test_value_and_value_ref_size() {
        assert!(size_of::<Value>() <= 32);
        assert!(size_of::<ValueRef<'_>>() <= 32);
        assert!(!std::mem::needs_drop::<ValueRef<'_>>());
    }

    #[test]
    fn test_display_zero_alloc_variants() -> Result<()> {
        assert_eq!(Value::Null.to_string(), "null");
        assert_eq!(Value::Bool(true).to_string(), "true");
        assert_eq!(Value::Bytes(b"rust".to_vec()).to_string(), "cnVzdA==");
        assert_eq!(Value::I64(-42).to_string(), "-42");
        assert_eq!(Value::F64(1.0).to_string(), "1");
        assert_eq!(Value::F64(1.25).to_string(), "1.25");
        assert_eq!(Value::String("hello".to_string()).to_string(), "hello");
        assert_eq!(
            Value::Date(civil::date(2024, 1, 2)).to_string(),
            "2024-01-02"
        );
        assert_eq!(
            Value::Decimal(Decimal::from_str("12.34")?).to_string(),
            "12.34"
        );
        assert_eq!(
            Value::Array(vec![Value::I32(1), Value::I32(2)]).to_string(),
            "1, 2"
        );
        let mut map = IndexMap::new();
        map.insert(Value::String("a".to_string()), Value::I32(1));
        map.insert(Value::String("b".to_string()), Value::I32(2));
        assert_eq!(Value::from(map).to_string(), "a=1, b=2");
        Ok(())
    }

    #[test]
    fn test_value_ref_roundtrip() {
        let orig = Value::String("zero-copy".to_string());
        let vref = orig.as_ref();
        assert_eq!(vref.as_str(), Some("zero-copy"));
        assert_eq!(vref.to_owned(), orig);
    }

    #[test]
    fn test_timestamp_to_utc_secs_and_nanos() -> Result<()> {
        let cases = [
            ("1969-12-31T23:59:59.500Z", -1i64, 500_000_000u32),
            ("1969-12-31T23:59:59.999999999Z", -1i64, 999_999_999u32),
            ("1969-12-31T23:59:59Z", -1i64, 0u32),
            ("1960-01-01T00:00:00.001Z", -315_619_200i64, 1_000_000u32),
            ("1970-01-01T00:00:00Z", 0i64, 0u32),
            ("1970-01-01T00:00:00.500Z", 0i64, 500_000_000u32),
            (
                "2025-03-15T09:08:07.123456789Z",
                1_742_029_687i64,
                123_456_789u32,
            ),
        ];
        for (iso, expected_secs, expected_nanos) in cases {
            let ts = Timestamp::from_str(iso)?;
            let (secs, nanos) = timestamp_to_utc_secs_and_nanos(ts)?;
            assert_eq!(
                (secs, nanos),
                (expected_secs, expected_nanos),
                "mismatch for {iso}"
            );
        }
        Ok(())
    }

    #[cfg(feature = "format")]
    #[test]
    fn test_value_formatter() -> Result<()> {
        let fmt = ValueFormatter::new("en")?;
        assert_eq!(Value::I64(1_000_000).to_formatted_string(&fmt), "1,000,000");
        assert_eq!(
            ValueRef::Str("abc").to_formatted_string(&fmt),
            "abc".to_string()
        );
        let int_fmt = ValueFormatter::integer_only("en")?;
        assert_eq!(int_fmt.format_integer(12345), "12,345");
        Ok(())
    }

    fn all_sample_values() -> Vec<Value> {
        let mut map = IndexMap::new();
        map.insert(Value::String("k1".to_string()), Value::I32(1));
        map.insert(Value::String("k2".to_string()), Value::Bool(false));
        vec![
            Value::Null,
            Value::Bool(true),
            Value::Bool(false),
            Value::Bytes(vec![b'a'; 60]),
            Value::I8(-8),
            Value::I16(-16),
            Value::I32(-32),
            Value::I64(-64),
            Value::I128(-128),
            Value::U8(8),
            Value::U16(16),
            Value::U32(32),
            Value::U64(64),
            Value::U128(128),
            Value::F32(1.0),
            Value::F32(1.25),
            Value::F32(f32::INFINITY),
            Value::F64(2.0),
            Value::F64(2.5),
            Value::F64(f64::NEG_INFINITY),
            Value::String("hello".to_string()),
            Value::Decimal(Decimal::new(1234, 2)),
            Value::Date(civil::date(2025, 3, 15)),
            Value::Time(civil::time(9, 8, 7, 0)),
            Value::DateTime(civil::datetime(2025, 3, 15, 9, 8, 7, 0)),
            Value::Uuid(Uuid::nil()),
            Value::Array(vec![Value::I32(1), Value::String("x".to_string())]),
            Value::map(map),
        ]
    }

    #[test]
    fn test_all_variants_display_eq_hash_and_conversions() {
        use std::collections::hash_map::DefaultHasher;

        let values = all_sample_values();
        for (i, val) in values.iter().enumerate() {
            let vref = val.as_ref();
            assert_eq!(vref.to_owned(), *val);
            assert_eq!(Value::from(vref), *val);
            assert_eq!(val.to_string(), vref.to_string());
            assert_eq!(val.is_null(), vref.is_null());
            assert_eq!(val.is_numeric(), vref.is_numeric());
            assert_eq!(val, val);
            assert_eq!(vref, vref);

            let mut h1 = DefaultHasher::new();
            let mut h2 = DefaultHasher::new();
            val.hash(&mut h1);
            vref.hash(&mut h2);
            assert_eq!(h1.finish(), h2.finish());

            if i > 0 {
                assert_ne!(val, &values[0]);
                assert_ne!(vref, values[0].as_ref());
            }
        }
    }

    #[test]
    fn test_value_ref_accessors() {
        assert!(ValueRef::Null.is_null());
        assert!(!ValueRef::Null.is_numeric());
        assert_eq!(ValueRef::Null.as_str(), None);
        assert_eq!(ValueRef::Null.as_bytes(), None);
        assert_eq!(ValueRef::Null.as_bool(), None);
        assert_eq!(ValueRef::Null.as_i64(), None);
        assert_eq!(ValueRef::Null.as_f64(), None);
        assert_eq!(ValueRef::Bytes(b"ab").as_bytes(), Some(&b"ab"[..]));
        assert_eq!(ValueRef::Bool(true).as_bool(), Some(true));
        assert_eq!(ValueRef::Str("s").as_str(), Some("s"));

        let i64_cases = [
            (ValueRef::I8(-1), Some(-1)),
            (ValueRef::I16(-2), Some(-2)),
            (ValueRef::I32(-3), Some(-3)),
            (ValueRef::I64(-4), Some(-4)),
            (ValueRef::U8(5), Some(5)),
            (ValueRef::U16(6), Some(6)),
            (ValueRef::U32(7), Some(7)),
            (ValueRef::U64(8), Some(8)),
            (ValueRef::U64(u64::MAX), None),
            (ValueRef::I128(9), Some(9)),
            (ValueRef::I128(i128::MAX), None),
            (ValueRef::U128(10), Some(10)),
            (ValueRef::U128(u128::MAX), None),
        ];
        for (vref, expected) in i64_cases {
            assert_eq!(vref.as_i64(), expected);
        }

        let f64_cases = [
            ValueRef::F32(1.5),
            ValueRef::F64(2.5),
            ValueRef::I8(1),
            ValueRef::I16(2),
            ValueRef::I32(3),
            ValueRef::U8(4),
            ValueRef::U16(5),
            ValueRef::U32(6),
        ];
        for vref in f64_cases {
            assert!(vref.as_f64().is_some());
        }
    }

    #[test]
    fn test_borrowed_array_and_map_ref() {
        let items = [Value::I32(1), Value::I32(2)];
        let arr_ref = ValueRef::Array(&items);
        assert_eq!(arr_ref.as_array(), Some(&items[..]));
        assert_eq!(arr_ref.as_map(), None);
        assert_eq!(
            arr_ref.into_owned(),
            Value::Array(vec![Value::I32(1), Value::I32(2)])
        );

        let mut m1 = IndexMap::new();
        m1.insert(Value::I32(1), Value::String("a".to_string()));
        let map_ref = ValueRef::Map(&m1);
        assert_eq!(map_ref.as_map(), Some(&m1));
        assert_eq!(map_ref.as_array(), None);
        assert_eq!(map_ref, ValueRef::Map(&m1));
        assert_eq!(map_ref.into_owned(), Value::Map(Box::new(m1)));
    }

    #[test]
    fn test_value_from_primitive_impls() {
        let pairs = [
            (Value::from(None), Value::Null),
            (Value::from(Some(Value::Bool(true))), Value::Bool(true)),
            (Value::from(true), Value::Bool(true)),
            (Value::from(vec![1u8, 2]), Value::Bytes(vec![1, 2])),
            (Value::from(-1i8), Value::I8(-1)),
            (Value::from(1u8), Value::U8(1)),
            (Value::from(-2i16), Value::I16(-2)),
            (Value::from(2u16), Value::U16(2)),
            (Value::from(-3i32), Value::I32(-3)),
            (Value::from(3u32), Value::U32(3)),
            (Value::from(-4i64), Value::I64(-4)),
            (Value::from(4u64), Value::U64(4)),
            (Value::from(-5isize), Value::I64(-5)),
            (Value::from(5usize), Value::U64(5)),
            (Value::from(-6i128), Value::I128(-6)),
            (Value::from(6u128), Value::U128(6)),
            (Value::from(1.5f32), Value::F32(1.5)),
            (Value::from(2.5f64), Value::F64(2.5)),
            (Value::from("abc"), Value::String("abc".to_string())),
            (
                Value::from("abc".to_string()),
                Value::String("abc".to_string()),
            ),
            (Value::from(Decimal::ZERO), Value::Decimal(Decimal::ZERO)),
            (
                Value::from(civil::date(2025, 1, 1)),
                Value::Date(civil::date(2025, 1, 1)),
            ),
            (
                Value::from(civil::time(1, 2, 3, 0)),
                Value::Time(civil::time(1, 2, 3, 0)),
            ),
            (
                Value::from(civil::datetime(2025, 1, 1, 1, 2, 3, 0)),
                Value::DateTime(civil::datetime(2025, 1, 1, 1, 2, 3, 0)),
            ),
            (Value::from(Uuid::nil()), Value::Uuid(Uuid::nil())),
            (
                Value::from(vec![Value::I8(1)]),
                Value::Array(vec![Value::I8(1)]),
            ),
        ];
        for (actual, expected) in pairs {
            assert_eq!(actual, expected);
        }
    }

    #[cfg(feature = "format")]
    #[test]
    fn test_value_formatter_all_variants_and_fallback() -> Result<()> {
        let fallback = ValueFormatter::new("en")?;
        assert!(fallback.date_formatter.set(None).is_ok());
        assert!(fallback.time_formatter.set(None).is_ok());
        assert!(fallback.datetime_formatter.set(None).is_ok());
        let dt = civil::datetime(2025, 3, 15, 14, 30, 0, 0);
        assert_eq!(fallback.format_date(&dt.date()), dt.date().to_string());
        assert_eq!(fallback.format_time(&dt.time()), dt.time().to_string());
        assert_eq!(fallback.format_datetime(&dt), dt.to_string());

        let fmt = ValueFormatter::new("invalid!!!locale")?;
        assert_eq!(fmt.locale_name(), "invalid!!!locale");

        let en = ValueFormatter::new("en")?;
        assert_ne!(en.format_date(&civil::date(2025, 3, 15)), "");
        assert_ne!(en.format_time(&civil::time(14, 30, 0, 0)), "");
        assert_ne!(
            en.format_datetime(&civil::datetime(2025, 3, 15, 14, 30, 0, 0)),
            ""
        );
        // Calling a second time hits initialized OnceCell
        assert_ne!(en.format_date(&civil::date(2025, 3, 16)), "");

        for val in all_sample_values() {
            let formatted = val.to_formatted_string(&en);
            assert_ne!(formatted, "");
        }
        Ok(())
    }

    #[cfg(feature = "serde")]
    #[test]
    fn test_serialization_fallbacks() -> Result<()> {
        let date = civil::date(-1, 12, 31);
        let datetime = date.at(23, 59, 59, 0);
        assert_eq!(
            serde_json::to_value(ValueRef::Date(date))?,
            date.to_string()
        );
        assert_eq!(
            serde_json::to_value(ValueRef::DateTime(datetime))?,
            datetime.to_string()
        );
        assert_eq!(serde_json::to_value(ValueRef::Json("{"))?, "{");
        Ok(())
    }

    #[cfg(feature = "serde")]
    #[test]
    fn test_value_and_value_ref_serialize_all_variants() -> Result<()> {
        for val in all_sample_values() {
            // Skip non-finite floats which serde_json serializes as null
            let json_val = serde_json::to_string(&val)?;
            let json_ref = serde_json::to_string(&val.as_ref())?;
            assert_eq!(json_val, json_ref);
        }
        Ok(())
    }

    #[cfg(feature = "json")]
    #[test]
    fn test_from_serde_json_value() {
        let json = serde_json::json!({
            "null": null,
            "bool": true,
            "uint": 42,
            "int": -7,
            "float": 1.25,
            "str": "hi",
            "arr": [1, "two"]
        });
        let val = Value::from(json);
        let map = val.as_ref().as_map().expect("JSON object");
        assert_eq!(
            map.get(&Value::String("null".to_string())),
            Some(&Value::Null)
        );
        assert_eq!(
            map.get(&Value::String("bool".to_string())),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            map.get(&Value::String("uint".to_string())),
            Some(&Value::U64(42))
        );
        assert_eq!(
            map.get(&Value::String("int".to_string())),
            Some(&Value::I64(-7))
        );
        assert_eq!(
            map.get(&Value::String("float".to_string())),
            Some(&Value::F64(1.25))
        );
        assert_eq!(
            map.get(&Value::String("str".to_string())),
            Some(&Value::String("hi".to_string()))
        );
        assert_eq!(
            map.get(&Value::String("arr".to_string())),
            Some(&Value::Array(vec![
                Value::U64(1),
                Value::String("two".to_string())
            ]))
        );
    }

    #[cfg(feature = "format")]
    #[test]
    fn test_value_formatter_date_time() {
        let date = civil::date(2024, 3, 15);
        let time = civil::time(10, 20, 30, 0);
        let datetime = DateTime::from_parts(date, time);
        let fmt = ValueFormatter::new("en").unwrap();
        assert_ne!(fmt.format_date(&date), "");
        assert_ne!(fmt.format_time(&time), "");
        assert_ne!(fmt.format_datetime(&datetime), "");
    }

    #[test]
    fn test_value_formatter_date_time_and_value_hash() {
        use std::collections::hash_map::DefaultHasher;

        let date = civil::date(2024, 3, 15);
        let time = civil::time(10, 20, 30, 0);
        let datetime = DateTime::from_parts(date, time);

        let mut map1 = IndexMap::new();
        map1.insert(Value::String("k".to_string()), Value::I32(1));
        let mut map2 = IndexMap::new();
        map2.insert(Value::String("k".to_string()), Value::I32(1));
        map2.insert(Value::String("k2".to_string()), Value::I32(2));
        assert_ne!(
            Value::Map(Box::new(map1.clone())),
            Value::Map(Box::new(map2))
        );

        let values = [
            Value::Null,
            Value::Bool(true),
            Value::Bytes(vec![1, 2]),
            Value::I8(1),
            Value::I16(2),
            Value::I32(3),
            Value::I64(4),
            Value::I128(5),
            Value::U8(6),
            Value::U16(7),
            Value::U32(8),
            Value::U64(9),
            Value::U128(10),
            Value::F32(1.5),
            Value::F64(2.5),
            Value::String("abc".to_string()),
            Value::Decimal(Decimal::from_str("12.34").unwrap()),
            Value::Date(date),
            Value::Time(time),
            Value::DateTime(datetime),
            Value::Uuid(Uuid::nil()),
            Value::Array(vec![Value::I32(1)]),
            Value::Map(Box::new(map1)),
        ];
        for value in &values {
            let mut hasher1 = DefaultHasher::new();
            value.hash(&mut hasher1);
            let mut hasher2 = DefaultHasher::new();
            value.hash(&mut hasher2);
            assert_eq!(hasher1.finish(), hasher2.finish());
        }
    }

    #[test]
    fn test_stack_decimal_and_temporal_format_matches_display() -> Result<()> {
        let decimals = [
            Decimal::ZERO,
            Decimal::from_str("-0")?,
            Decimal::from_str("-0.00")?,
            Decimal::from_str("0.00")?,
            Decimal::from_str("0.005")?,
            Decimal::from_str("-0.005")?,
            Decimal::from_str("123")?,
            Decimal::from_str("-123")?,
            Decimal::from_str("123.00")?,
            Decimal::from_str("123.456789")?,
            Decimal::from_str("-9876543210.000123")?,
            Decimal::from_i128_with_scale(1, 28),
            Decimal::from_i128_with_scale(-1, 28),
            Decimal::MAX,
            Decimal::MIN,
        ];
        for dec in decimals {
            let mut buf = [0u8; 40];
            assert_eq!(format_decimal(dec, &mut buf), dec.to_string(), "dec={dec}");
            assert_eq!(ValueRef::Decimal(dec).to_string(), dec.to_string());
        }

        let dates = [
            civil::date(0, 1, 1),
            civil::date(1970, 1, 1),
            civil::date(2025, 12, 31),
            civil::date(9999, 12, 31),
            civil::date(-44, 3, 15),
        ];
        for date in dates {
            assert_eq!(ValueRef::Date(date).to_string(), date.to_string());
        }

        let times = [
            civil::time(0, 0, 0, 0),
            civil::time(9, 8, 7, 1),
            civil::time(9, 8, 7, 10),
            civil::time(9, 8, 7, 1_000),
            civil::time(9, 8, 7, 123_000_000),
            civil::time(9, 8, 7, 123_400_000),
            civil::time(9, 8, 7, 500_000_000),
            civil::time(23, 59, 59, 999_999_999),
        ];
        for time in times {
            let mut buf = [0u8; 18];
            assert_eq!(format_time(time, &mut buf), time.to_string());
            assert_eq!(ValueRef::Time(time).to_string(), time.to_string());
            let dt = DateTime::from_parts(civil::date(2025, 6, 15), time);
            assert_eq!(ValueRef::DateTime(dt).to_string(), dt.to_string());
        }
        let neg_dt = DateTime::from_parts(civil::date(-100, 1, 1), civil::time(1, 2, 3, 0));
        assert_eq!(ValueRef::DateTime(neg_dt).to_string(), neg_dt.to_string());
        Ok(())
    }

    #[test]
    fn test_value_ref_json_variant() {
        let raw = r#"{"a":1,"b":"hi"}"#;
        let vref = ValueRef::Json(raw);
        assert_eq!(ValueRef::Str(raw).as_json(), None);
        assert_eq!(vref.as_json(), Some(raw));
        assert_eq!(vref.as_str(), Some(raw));
        assert_eq!(vref.to_string(), raw);
        assert_eq!(vref, ValueRef::Json(raw));
        assert_ne!(vref, ValueRef::Str(raw));
    }

    #[test]
    fn test_value_ref_canonical_float_eq_hash_and_scientific_display() {
        fn hash_of(v: ValueRef<'_>) -> u64 {
            let mut h = std::hash::DefaultHasher::new();
            v.hash(&mut h);
            h.finish()
        }

        // -0.0 and +0.0 compare equal and produce identical hashes
        assert_eq!(ValueRef::F32(-0.0), ValueRef::F32(0.0));
        assert_eq!(hash_of(ValueRef::F32(-0.0)), hash_of(ValueRef::F32(0.0)));
        assert_eq!(ValueRef::F64(-0.0), ValueRef::F64(0.0));
        assert_eq!(hash_of(ValueRef::F64(-0.0)), hash_of(ValueRef::F64(0.0)));

        // Distinct NaN payloads compare equal and produce identical hashes
        let nan_f32_a = ValueRef::F32(f32::from_bits(0x7fc0_0001));
        let nan_f32_b = ValueRef::F32(f32::from_bits(0x7fc0_0002));
        assert_eq!(nan_f32_a, nan_f32_b);
        assert_eq!(hash_of(nan_f32_a), hash_of(nan_f32_b));

        let nan_f64_a = ValueRef::F64(f64::from_bits(0x7ff8_0000_0000_0001));
        let nan_f64_b = ValueRef::F64(f64::from_bits(0x7ff8_0000_0000_0002));
        assert_eq!(nan_f64_a, nan_f64_b);
        assert_eq!(hash_of(nan_f64_a), hash_of(nan_f64_b));

        // write_f32 / write_f64 match Rust Display even for scientific-range magnitudes
        for f in [
            0.0f64,
            -0.0,
            1.5,
            1e20,
            1e-6,
            -1e18,
            f64::NAN,
            f64::INFINITY,
        ] {
            let mut out = String::new();
            write_f64(f, &mut out).expect("write_f64");
            assert_eq!(out, f.to_string(), "f64={f}");
        }
        for f in [
            0.0f32,
            -0.0,
            1.5,
            1e10,
            1e30,
            1e-6,
            f32::NAN,
            f32::NEG_INFINITY,
        ] {
            let mut out = String::new();
            write_f32(f, &mut out).expect("write_f32");
            assert_eq!(out, f.to_string(), "f32={f}");
        }
    }

    #[cfg(feature = "json")]
    #[test]
    fn test_value_ref_json_owned_and_serialize() -> Result<()> {
        let raw = r#"{"a":1,"b":"hi"}"#;
        let vref = ValueRef::Json(raw);
        assert_eq!(
            vref.into_owned(),
            Value::from(serde_json::json!({"a": 1, "b": "hi"}))
        );
        assert_eq!(
            ValueRef::Json("not-json").into_owned(),
            Value::String("not-json".to_string())
        );
        assert_eq!(serde_json::to_string(&vref)?, raw);
        Ok(())
    }

    #[test]
    fn test_value_and_value_ref_timestamp() -> Result<()> {
        let ts: Timestamp = "2025-06-15T12:34:56.789Z".parse()?;
        let v = Value::from(ts);
        let vr = v.as_ref();
        assert_eq!(vr, ValueRef::Timestamp(ts));
        assert_eq!(vr.as_timestamp(), Some(ts));
        assert_eq!(ValueRef::Null.as_timestamp(), None);
        assert_eq!(vr.into_owned(), v);
        assert_eq!(v.to_string(), "2025-06-15T12:34:56.789Z");
        assert_eq!(vr.to_string(), "2025-06-15T12:34:56.789Z");

        let mut h1 = std::collections::hash_map::DefaultHasher::new();
        let mut h2 = std::collections::hash_map::DefaultHasher::new();
        v.hash(&mut h1);
        vr.hash(&mut h2);
        assert_eq!(h1.finish(), h2.finish());
        Ok(())
    }

    #[cfg(feature = "format")]
    #[test]
    fn test_value_timestamp_format() -> Result<()> {
        let ts: Timestamp = "2025-06-15T12:34:56.789Z".parse()?;
        let fmt = ValueFormatter::new("en")?;
        assert_eq!(
            Value::from(ts).to_formatted_string(&fmt),
            "2025-06-15T12:34:56.789Z"
        );
        Ok(())
    }

    #[cfg(feature = "json")]
    #[test]
    fn test_value_timestamp_serialize() -> Result<()> {
        let ts: Timestamp = "2025-06-15T12:34:56.789Z".parse()?;
        assert_eq!(
            serde_json::to_string(&ValueRef::Timestamp(ts))?,
            r#""2025-06-15T12:34:56.789Z""#
        );
        Ok(())
    }

    #[test]
    fn test_short_format_buffer_leaves_position_unchanged() {
        let mut buf = [0u8; 1];
        let mut pos = 0;
        push_slice(&mut buf, &mut pos, b"too long");
        assert_eq!(pos, 0);
        push_byte(&mut buf, &mut pos, b'1');
        push_byte(&mut buf, &mut pos, b'2');
        assert_eq!(pos, 1);
        assert_eq!(&buf, b"1");
    }
}
