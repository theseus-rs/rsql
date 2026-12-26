use crate::error::{Error, Result};
use crate::schema::ResultSchema;
use crate::value::{Value, ValueRef};
use jiff::civil::{Date, DateTime, Time};
use rust_decimal::Decimal;
use std::borrow::Cow;
use std::fmt::Debug;
use std::sync::Arc;
use uuid::Uuid;

/// A single borrowed row in a [`QueryResult`](crate::QueryResult).
///
/// Drivers implement `get_ref` to return zero-copy [`ValueRef`] views directly from their wire
/// buffer, page, or columnar chunk without allocating owned `String`/`Vec<u8>` payloads.
pub trait Row: Debug + Send + Sync {
    /// Returns the schema shared across all rows in this result set.
    fn schema(&self) -> &ResultSchema;

    /// Returns the number of columns in this row.
    fn len(&self) -> usize {
        self.schema().len()
    }

    /// Returns `true` if this row has zero columns.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns a zero-copy [`ValueRef`] for the column at 0-based `index`.
    ///
    /// # Errors
    /// Returns [`Error::Decode`] if `index` is out of bounds or decoding fails.
    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>>;

    /// Materializes every column of this row into an owned `Vec<Value>`.
    ///
    /// # Errors
    /// Returns an error if any column fails to decode.
    fn to_owned_values(&self) -> Result<Vec<Value>> {
        let len = self.len();
        let mut values = Vec::with_capacity(len);
        for index in 0..len {
            values.push(self.get_ref(index)?.into_owned());
        }
        Ok(values)
    }
}

/// Extension methods for typed zero-copy access on any [`Row`] (including `&dyn Row`).
pub trait RowExt: Row {
    /// Decodes the column at 0-based `index` into `T` via [`FromValueRef`].
    ///
    /// # Errors
    /// Returns [`Error::Decode`] if `index` is out of bounds or type conversion fails.
    fn get<'a, T: FromValueRef<'a>>(&'a self, index: usize) -> Result<T> {
        let value = self.get_ref(index)?;
        T::from_value_ref(value)
    }

    /// Returns a zero-copy [`ValueRef`] for the column matching `name`.
    ///
    /// # Errors
    /// Returns [`Error::Decode`] if no column matches `name` or decoding fails.
    fn get_ref_by_name(&self, name: &str) -> Result<ValueRef<'_>> {
        let index = self
            .schema()
            .index_of(name)
            .ok_or_else(|| Error::Decode(format!("column not found: {name}")))?;
        self.get_ref(index)
    }

    /// Decodes the column matching `name` into `T` via [`FromValueRef`].
    ///
    /// # Errors
    /// Returns [`Error::Decode`] if no column matches `name` or type conversion fails.
    fn get_by_name<'a, T: FromValueRef<'a>>(&'a self, name: &str) -> Result<T> {
        let value = self.get_ref_by_name(name)?;
        T::from_value_ref(value)
    }

    /// Decodes this entire row into `T` via [`FromRow`].
    ///
    /// # Errors
    /// Returns an error if any field fails to decode.
    fn decode<'a, T: FromRow<'a>>(&'a self) -> Result<T>
    where
        Self: Sized,
    {
        T::from_row(self)
    }
}

impl<R: Row + ?Sized> RowExt for R {}

impl dyn Row + '_ {
    /// Decodes this dynamically dispatched row into `T` via [`FromRow`].
    ///
    /// # Errors
    /// Returns an error if any field fails to decode.
    pub fn decode_as<'a, T: FromRow<'a>>(&'a self) -> Result<T> {
        T::from_row(self)
    }
}

/// Trait for decoding a Rust type from a borrowed [`ValueRef`].
pub trait FromValueRef<'a>: Sized {
    /// Decode `Self` from `value`.
    ///
    /// # Errors
    /// Returns [`Error::Decode`] when `value` cannot be represented as `Self`.
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self>;
}

/// Trait for decoding a typed Rust struct or tuple from a borrowed [`Row`].
pub trait FromRow<'a>: Sized {
    /// Decode `Self` from `row`.
    ///
    /// # Errors
    /// Returns [`Error::Decode`] if any required column is missing or fails to decode.
    fn from_row(row: &'a dyn Row) -> Result<Self>;
}

/// An owned [`Row`] backed by a `Vec<Value>` and shared [`ResultSchema`].
#[derive(Clone, Debug)]
pub struct OwnedRow {
    schema: Arc<ResultSchema>,
    values: Vec<Value>,
}

impl OwnedRow {
    /// Creates a new [`OwnedRow`].
    #[must_use]
    pub const fn new(schema: Arc<ResultSchema>, values: Vec<Value>) -> Self {
        Self { schema, values }
    }

    /// Returns the underlying slice of [`Value`]s.
    #[must_use]
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    /// Consumes the row and returns its owned `Vec<Value>`.
    #[must_use]
    pub fn into_values(self) -> Vec<Value> {
        self.values
    }
}

impl Row for OwnedRow {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn len(&self) -> usize {
        self.values.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.values
            .get(index)
            .map(Value::as_ref)
            .ok_or_else(|| Error::Decode(format!("column index {index} out of bounds")))
    }
}

/// A zero-allocation [`Row`] borrowing a `&[Value]` slice and `&ResultSchema`.
#[derive(Clone, Copy, Debug)]
pub struct SliceRow<'a> {
    schema: &'a ResultSchema,
    values: &'a [Value],
}

impl<'a> SliceRow<'a> {
    /// Creates a new [`SliceRow`].
    #[must_use]
    pub const fn new(schema: &'a ResultSchema, values: &'a [Value]) -> Self {
        Self { schema, values }
    }
}

impl Row for SliceRow<'_> {
    fn schema(&self) -> &ResultSchema {
        self.schema
    }

    fn len(&self) -> usize {
        self.values.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.values
            .get(index)
            .map(Value::as_ref)
            .ok_or_else(|| Error::Decode(format!("column index {index} out of bounds")))
    }
}

fn type_mismatch(expected: &str, value: &ValueRef<'_>) -> Error {
    Error::Decode(format!("expected {expected}, got {value:?}"))
}

impl<'a> FromValueRef<'a> for ValueRef<'a> {
    fn from_value_ref(value: Self) -> Result<Self> {
        Ok(value)
    }
}

impl<'a> FromValueRef<'a> for Value {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        Ok(value.into_owned())
    }
}

impl<'a, T: FromValueRef<'a>> FromValueRef<'a> for Option<T> {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        if value.is_null() {
            Ok(None)
        } else {
            T::from_value_ref(value).map(Some)
        }
    }
}

impl<'a> FromValueRef<'a> for bool {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Bool(v) => Ok(v),
            ValueRef::I8(v) => Ok(v != 0),
            ValueRef::I16(v) => Ok(v != 0),
            ValueRef::I32(v) => Ok(v != 0),
            ValueRef::I64(v) => Ok(v != 0),
            ValueRef::U8(v) => Ok(v != 0),
            other => Err(type_mismatch("bool", &other)),
        }
    }
}

fn map_int_err<E: std::fmt::Display>(error: E) -> Error {
    Error::Decode(error.to_string())
}

macro_rules! impl_from_value_ref_int {
    ($target:ty) => {
        impl<'a> FromValueRef<'a> for $target {
            fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
                match value {
                    ValueRef::I8(v) => Self::try_from(v).map_err(map_int_err),
                    ValueRef::I16(v) => Self::try_from(v).map_err(map_int_err),
                    ValueRef::I32(v) => Self::try_from(v).map_err(map_int_err),
                    ValueRef::I64(v) => Self::try_from(v).map_err(map_int_err),
                    ValueRef::I128(v) => Self::try_from(v).map_err(map_int_err),
                    ValueRef::U8(v) => Self::try_from(v).map_err(map_int_err),
                    ValueRef::U16(v) => Self::try_from(v).map_err(map_int_err),
                    ValueRef::U32(v) => Self::try_from(v).map_err(map_int_err),
                    ValueRef::U64(v) => Self::try_from(v).map_err(map_int_err),
                    ValueRef::U128(v) => Self::try_from(v).map_err(map_int_err),
                    other => Err(type_mismatch(stringify!($target), &other)),
                }
            }
        }
    };
}

impl_from_value_ref_int!(i8);
impl_from_value_ref_int!(i16);
impl_from_value_ref_int!(i32);
impl_from_value_ref_int!(i64);
impl_from_value_ref_int!(i128);
impl_from_value_ref_int!(isize);
impl_from_value_ref_int!(u8);
impl_from_value_ref_int!(u16);
impl_from_value_ref_int!(u32);
impl_from_value_ref_int!(u64);
impl_from_value_ref_int!(u128);
impl_from_value_ref_int!(usize);

impl<'a> FromValueRef<'a> for f32 {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::F32(v) => Ok(v),
            #[expect(
                clippy::cast_possible_truncation,
                reason = "explicit f64 -> f32 narrowing when caller requests f32"
            )]
            ValueRef::F64(v) => Ok(v as Self),
            ValueRef::I8(v) => Ok(Self::from(v)),
            ValueRef::I16(v) => Ok(Self::from(v)),
            ValueRef::U8(v) => Ok(Self::from(v)),
            ValueRef::U16(v) => Ok(Self::from(v)),
            other => Err(type_mismatch("f32", &other)),
        }
    }
}

impl<'a> FromValueRef<'a> for f64 {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::F64(v) => Ok(v),
            ValueRef::F32(v) => Ok(Self::from(v)),
            ValueRef::I8(v) => Ok(Self::from(v)),
            ValueRef::I16(v) => Ok(Self::from(v)),
            ValueRef::I32(v) => Ok(Self::from(v)),
            ValueRef::U8(v) => Ok(Self::from(v)),
            ValueRef::U16(v) => Ok(Self::from(v)),
            ValueRef::U32(v) => Ok(Self::from(v)),
            other => Err(type_mismatch("f64", &other)),
        }
    }
}

impl<'a> FromValueRef<'a> for &'a str {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Str(v) => Ok(v),
            other => Err(type_mismatch("&str", &other)),
        }
    }
}

impl<'a> FromValueRef<'a> for String {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Str(v) => Ok(v.to_string()),
            other => Err(type_mismatch("String", &other)),
        }
    }
}

impl<'a> FromValueRef<'a> for Cow<'a, str> {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Str(v) => Ok(Cow::Borrowed(v)),
            other => Err(type_mismatch("Cow<str>", &other)),
        }
    }
}

impl<'a> FromValueRef<'a> for &'a [u8] {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Bytes(v) => Ok(v),
            other => Err(type_mismatch("&[u8]", &other)),
        }
    }
}

impl<'a> FromValueRef<'a> for Vec<u8> {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Bytes(v) => Ok(v.to_vec()),
            other => Err(type_mismatch("Vec<u8>", &other)),
        }
    }
}

impl<'a> FromValueRef<'a> for Decimal {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Decimal(v) => Ok(v),
            ValueRef::Str(s) => s
                .parse()
                .map_err(|e| Error::Decode(format!("invalid decimal {s}: {e}"))),
            other => Err(type_mismatch("Decimal", &other)),
        }
    }
}

impl<'a> FromValueRef<'a> for Date {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Date(v) => Ok(v),
            ValueRef::Str(s) => s
                .parse()
                .map_err(|e| Error::Decode(format!("invalid date {s}: {e}"))),
            other => Err(type_mismatch("Date", &other)),
        }
    }
}

impl<'a> FromValueRef<'a> for Time {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Time(v) => Ok(v),
            ValueRef::Str(s) => s
                .parse()
                .map_err(|e| Error::Decode(format!("invalid time {s}: {e}"))),
            other => Err(type_mismatch("Time", &other)),
        }
    }
}

impl<'a> FromValueRef<'a> for DateTime {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::DateTime(v) => Ok(v),
            ValueRef::Str(s) => s
                .parse()
                .map_err(|e| Error::Decode(format!("invalid datetime {s}: {e}"))),
            other => Err(type_mismatch("DateTime", &other)),
        }
    }
}

impl<'a> FromValueRef<'a> for Uuid {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Uuid(v) => Ok(v),
            ValueRef::Str(s) => s
                .parse()
                .map_err(|e| Error::Decode(format!("invalid uuid {s}: {e}"))),
            other => Err(type_mismatch("Uuid", &other)),
        }
    }
}

macro_rules! impl_from_row_tuple {
    ($(($idx:tt, $name:ident)),+ $(,)?) => {
        impl<'a, $($name: FromValueRef<'a>),+> FromRow<'a> for ($($name,)+) {
            fn from_row(row: &'a dyn Row) -> Result<Self> {
                Ok(($(
                    $name::from_value_ref(row.get_ref($idx)?)?,
                )+))
            }
        }
    };
}

impl_from_row_tuple!((0, T0));
impl_from_row_tuple!((0, T0), (1, T1));
impl_from_row_tuple!((0, T0), (1, T1), (2, T2));
impl_from_row_tuple!((0, T0), (1, T1), (2, T2), (3, T3));
impl_from_row_tuple!((0, T0), (1, T1), (2, T2), (3, T3), (4, T4));
impl_from_row_tuple!((0, T0), (1, T1), (2, T2), (3, T3), (4, T4), (5, T5));
impl_from_row_tuple!(
    (0, T0),
    (1, T1),
    (2, T2),
    (3, T3),
    (4, T4),
    (5, T5),
    (6, T6)
);
impl_from_row_tuple!(
    (0, T0),
    (1, T1),
    (2, T2),
    (3, T3),
    (4, T4),
    (5, T5),
    (6, T6),
    (7, T7)
);
impl_from_row_tuple!(
    (0, T0),
    (1, T1),
    (2, T2),
    (3, T3),
    (4, T4),
    (5, T5),
    (6, T6),
    (7, T7),
    (8, T8)
);
impl_from_row_tuple!(
    (0, T0),
    (1, T1),
    (2, T2),
    (3, T3),
    (4, T4),
    (5, T5),
    (6, T6),
    (7, T7),
    (8, T8),
    (9, T9)
);
impl_from_row_tuple!(
    (0, T0),
    (1, T1),
    (2, T2),
    (3, T3),
    (4, T4),
    (5, T5),
    (6, T6),
    (7, T7),
    (8, T8),
    (9, T9),
    (10, T10)
);
impl_from_row_tuple!(
    (0, T0),
    (1, T1),
    (2, T2),
    (3, T3),
    (4, T4),
    (5, T5),
    (6, T6),
    (7, T7),
    (8, T8),
    (9, T9),
    (10, T10),
    (11, T11)
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_owned_row_zero_copy_access() -> Result<()> {
        let schema = ResultSchema::from_names(["id", "name", "note"]);
        let row = OwnedRow::new(
            schema,
            vec![
                Value::I64(42),
                Value::String("Alice".to_string()),
                Value::Null,
            ],
        );
        let dyn_row: &dyn Row = &row;
        assert_eq!(dyn_row.get::<i64>(0)?, 42);
        assert_eq!(dyn_row.get::<&str>(1)?, "Alice");
        assert_eq!(dyn_row.get_by_name::<Option<&str>>("note")?, None);

        let tuple: (i64, &str, Option<&str>) = dyn_row.decode_as()?;
        assert_eq!(tuple, (42, "Alice", None));
        Ok(())
    }

    #[derive(Debug)]
    struct DefaultLenRow {
        schema: Arc<ResultSchema>,
    }

    impl Row for DefaultLenRow {
        fn schema(&self) -> &ResultSchema {
            &self.schema
        }

        fn get_ref(&self, _index: usize) -> Result<ValueRef<'_>> {
            Ok(ValueRef::Null)
        }
    }

    #[test]
    fn test_owned_row_and_slice_row_methods() -> Result<()> {
        let schema = ResultSchema::from_names(["id", "name"]);
        let values = vec![Value::I64(1), Value::String("Bob".to_string())];

        let slice_row = SliceRow::new(&schema, &values);
        assert_eq!(slice_row.schema().len(), 2);
        assert_eq!(slice_row.len(), 2);
        assert!(!slice_row.is_empty());
        assert_eq!(slice_row.get_ref(0)?, ValueRef::I64(1));
        assert_eq!(slice_row.get_ref_by_name("name")?, ValueRef::Str("Bob"));
        assert!(slice_row.get_ref(5).is_err());
        assert!(slice_row.get_ref_by_name("missing").is_err());
        assert_eq!(slice_row.to_owned_values()?, values);
        let decoded: (i64, String) = slice_row.decode()?;
        assert_eq!(decoded, (1, "Bob".to_string()));

        let owned = OwnedRow::new(Arc::clone(&schema), values.clone());
        assert_eq!(owned.values(), values.as_slice());
        assert_eq!(owned.len(), 2);
        assert!(!owned.is_empty());
        assert!(owned.get_ref(5).is_err());
        assert_eq!(owned.into_values(), values);

        let empty_schema = ResultSchema::empty();
        let empty_owned = OwnedRow::new(empty_schema, Vec::new());
        assert!(empty_owned.is_empty());

        // Exercise default Row::len() implementation
        let default_row = DefaultLenRow { schema };
        assert_eq!(default_row.len(), 2);
        assert!(!default_row.is_empty());
        assert_eq!(default_row.get_ref(0)?, ValueRef::Null);
        Ok(())
    }

    #[test]
    fn test_from_value_ref_value_option_and_bool() -> Result<()> {
        assert_eq!(
            ValueRef::from_value_ref(ValueRef::I32(5))?,
            ValueRef::I32(5)
        );
        assert_eq!(
            Value::from_value_ref(ValueRef::Str("hi"))?,
            Value::String("hi".to_string())
        );

        assert_eq!(Option::<i32>::from_value_ref(ValueRef::Null)?, None);
        assert_eq!(Option::<i32>::from_value_ref(ValueRef::I32(9))?, Some(9));
        assert!(Option::<i32>::from_value_ref(ValueRef::Str("bad")).is_err());

        let bool_cases = [
            (ValueRef::Bool(true), true),
            (ValueRef::Bool(false), false),
            (ValueRef::I8(1), true),
            (ValueRef::I16(0), false),
            (ValueRef::I32(2), true),
            (ValueRef::I64(0), false),
            (ValueRef::U8(1), true),
        ];
        for (input, expected) in bool_cases {
            assert_eq!(bool::from_value_ref(input)?, expected);
        }
        assert!(bool::from_value_ref(ValueRef::Str("true")).is_err());
        Ok(())
    }

    #[test]
    fn test_from_value_ref_floats() -> Result<()> {
        let f32_cases = [
            (ValueRef::F32(1.5), 1.5f32),
            (ValueRef::F64(2.5), 2.5f32),
            (ValueRef::I8(-3), -3.0f32),
            (ValueRef::I16(4), 4.0f32),
            (ValueRef::U8(5), 5.0f32),
            (ValueRef::U16(6), 6.0f32),
        ];
        for (input, expected) in f32_cases {
            assert_eq!(f32::from_value_ref(input)?.to_bits(), expected.to_bits());
        }
        assert!(f32::from_value_ref(ValueRef::Str("nope")).is_err());

        let f64_cases = [
            (ValueRef::F64(1.5), 1.5f64),
            (ValueRef::F32(2.5), 2.5f64),
            (ValueRef::I8(-3), -3.0f64),
            (ValueRef::I16(4), 4.0f64),
            (ValueRef::I32(5), 5.0f64),
            (ValueRef::U8(6), 6.0f64),
            (ValueRef::U16(7), 7.0f64),
            (ValueRef::U32(8), 8.0f64),
        ];
        for (input, expected) in f64_cases {
            assert_eq!(f64::from_value_ref(input)?.to_bits(), expected.to_bits());
        }
        assert!(f64::from_value_ref(ValueRef::Str("nope")).is_err());
        Ok(())
    }

    fn verify_int_type<T>() -> Result<()>
    where
        T: for<'a> FromValueRef<'a> + PartialEq + Debug + TryFrom<u8>,
        <T as TryFrom<u8>>::Error: std::fmt::Display,
    {
        let inputs = [
            (ValueRef::I8(1), 1u8),
            (ValueRef::I16(2), 2u8),
            (ValueRef::I32(3), 3u8),
            (ValueRef::I64(4), 4u8),
            (ValueRef::I128(5), 5u8),
            (ValueRef::U8(6), 6u8),
            (ValueRef::U16(7), 7u8),
            (ValueRef::U32(8), 8u8),
            (ValueRef::U64(9), 9u8),
            (ValueRef::U128(10), 10u8),
        ];
        for (val, expected) in inputs {
            let expected_t = T::try_from(expected).map_err(map_int_err)?;
            assert_eq!(T::from_value_ref(val)?, expected_t);
        }
        assert!(T::from_value_ref(ValueRef::Bool(true)).is_err());
        Ok(())
    }

    #[test]
    fn test_from_value_ref_all_integers() -> Result<()> {
        verify_int_type::<i8>()?;
        verify_int_type::<i16>()?;
        verify_int_type::<i32>()?;
        verify_int_type::<i64>()?;
        verify_int_type::<i128>()?;
        verify_int_type::<isize>()?;
        verify_int_type::<u8>()?;
        verify_int_type::<u16>()?;
        verify_int_type::<u32>()?;
        verify_int_type::<u64>()?;
        verify_int_type::<u128>()?;
        verify_int_type::<usize>()?;

        assert!(u8::from_value_ref(ValueRef::I8(-1)).is_err());
        assert!(i8::from_value_ref(ValueRef::I64(1000)).is_err());
        Ok(())
    }

    #[test]
    fn test_from_value_ref_strings_and_bytes() -> Result<()> {
        assert_eq!(<&str>::from_value_ref(ValueRef::Str("abc"))?, "abc");
        assert!(<&str>::from_value_ref(ValueRef::I32(1)).is_err());
        assert_eq!(String::from_value_ref(ValueRef::Str("abc"))?, "abc");
        assert!(String::from_value_ref(ValueRef::I32(1)).is_err());
        assert_eq!(
            Cow::<str>::from_value_ref(ValueRef::Str("abc"))?,
            Cow::Borrowed("abc")
        );
        assert!(Cow::<str>::from_value_ref(ValueRef::I32(1)).is_err());

        assert_eq!(<&[u8]>::from_value_ref(ValueRef::Bytes(b"xy"))?, b"xy");
        assert!(<&[u8]>::from_value_ref(ValueRef::I32(1)).is_err());
        assert_eq!(
            Vec::<u8>::from_value_ref(ValueRef::Bytes(b"xy"))?,
            b"xy".to_vec()
        );
        assert!(Vec::<u8>::from_value_ref(ValueRef::I32(1)).is_err());
        Ok(())
    }

    #[test]
    fn test_from_value_ref_temporal_and_uuid() -> Result<()> {
        let dec = Decimal::new(1234, 2);
        assert_eq!(Decimal::from_value_ref(ValueRef::Decimal(dec))?, dec);
        assert_eq!(Decimal::from_value_ref(ValueRef::Str("12.34"))?, dec);
        assert!(Decimal::from_value_ref(ValueRef::Str("not-dec")).is_err());
        assert!(Decimal::from_value_ref(ValueRef::Bool(true)).is_err());

        let date = Date::constant(2025, 6, 7);
        assert_eq!(Date::from_value_ref(ValueRef::Date(date))?, date);
        assert_eq!(Date::from_value_ref(ValueRef::Str("2025-06-07"))?, date);
        assert!(Date::from_value_ref(ValueRef::Str("bad-date")).is_err());
        assert!(Date::from_value_ref(ValueRef::Bool(true)).is_err());

        let time = Time::constant(12, 34, 56, 0);
        assert_eq!(Time::from_value_ref(ValueRef::Time(time))?, time);
        assert_eq!(Time::from_value_ref(ValueRef::Str("12:34:56"))?, time);
        assert!(Time::from_value_ref(ValueRef::Str("bad-time")).is_err());
        assert!(Time::from_value_ref(ValueRef::Bool(true)).is_err());

        let dt = DateTime::constant(2025, 6, 7, 12, 34, 56, 0);
        assert_eq!(DateTime::from_value_ref(ValueRef::DateTime(dt))?, dt);
        assert_eq!(
            DateTime::from_value_ref(ValueRef::Str("2025-06-07T12:34:56"))?,
            dt
        );
        assert!(DateTime::from_value_ref(ValueRef::Str("bad-dt")).is_err());
        assert!(DateTime::from_value_ref(ValueRef::Bool(true)).is_err());

        let uuid = Uuid::nil();
        assert_eq!(Uuid::from_value_ref(ValueRef::Uuid(uuid))?, uuid);
        assert_eq!(
            Uuid::from_value_ref(ValueRef::Str("00000000-0000-0000-0000-000000000000"))?,
            uuid
        );
        assert!(Uuid::from_value_ref(ValueRef::Str("bad-uuid")).is_err());
        assert!(Uuid::from_value_ref(ValueRef::Bool(true)).is_err());
        Ok(())
    }

    #[test]
    fn test_from_row_all_tuple_arities() -> Result<()> {
        let names: Vec<String> = (0..12).map(|i| format!("c{i}")).collect();
        let schema = ResultSchema::from_names(names);
        let values: Vec<Value> = (0..12).map(Value::I32).collect();
        let row = OwnedRow::new(schema, values);
        let r: &dyn Row = &row;

        assert_eq!(r.decode_as::<(i32,)>()?, (0,));
        assert_eq!(r.decode_as::<(i32, i32)>()?, (0, 1));
        assert_eq!(r.decode_as::<(i32, i32, i32)>()?, (0, 1, 2));
        assert_eq!(r.decode_as::<(i32, i32, i32, i32)>()?, (0, 1, 2, 3));
        assert_eq!(r.decode_as::<(i32, i32, i32, i32, i32)>()?, (0, 1, 2, 3, 4));
        assert_eq!(
            r.decode_as::<(i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5)
        );
        assert_eq!(
            r.decode_as::<(i32, i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5, 6)
        );
        assert_eq!(
            r.decode_as::<(i32, i32, i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5, 6, 7)
        );
        assert_eq!(
            r.decode_as::<(i32, i32, i32, i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5, 6, 7, 8)
        );
        assert_eq!(
            r.decode_as::<(i32, i32, i32, i32, i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5, 6, 7, 8, 9)
        );
        assert_eq!(
            r.decode_as::<(i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10)
        );
        assert_eq!(
            r.decode_as::<(i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11)
        );
        Ok(())
    }
}
