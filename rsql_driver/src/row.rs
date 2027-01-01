use crate::error::{Error, Result};
use crate::schema::ResultSchema;
use crate::value::{Value, ValueRef};
use indexmap::IndexMap;
use jiff::civil::{Date, DateTime, Time};
use rust_decimal::Decimal;
use std::borrow::Cow;
use std::fmt::Debug;
use std::hash::Hash;
use std::sync::Arc;
use uuid::Uuid;

/// A single borrowed row in a [`QueryResult`](crate::QueryResult).
///
/// Drivers implement [`Row::get_ref`] for dynamic zero-copy [`ValueRef`] access (formatters,
/// generic inspection) and override the typed fast-path getters (`get_bool`, `get_i32`, `get_i64`,
/// `get_f32`, `get_f64`, `get_str`, `get_bytes`, `is_null`) so [`FromSql`] and [`FromRow`]
/// decode directly from native buffers without constructing intermediate [`ValueRef`] enums.
///
/// `Row` intentionally does not require `Send + Sync` so local synchronous drivers (such as
/// `rusqlite::Row<'_>`) can implement `Row` directly over native cursors without copying rows
/// across threads.
pub trait Row: Debug {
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
    /// Returns [`ErrorKind::Decode`](crate::ErrorKind::Decode) if `index` is out of bounds or
    /// decoding fails.
    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>>;

    /// Returns `true` if the column at 0-based `index` is SQL `NULL`.
    ///
    /// # Errors
    /// Returns an error if `index` is out of bounds or decoding fails.
    fn is_null(&self, index: usize) -> Result<bool> {
        Ok(self.get_ref(index)?.is_null())
    }

    /// Fast-path typed boolean getter returning `Ok(None)` on SQL `NULL`.
    ///
    /// # Errors
    /// Returns an error if `index` is out of bounds or the cell cannot be decoded as `bool`.
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => bool::from_value_ref(value).map(Some),
        }
    }

    /// Fast-path typed `i32` getter returning `Ok(None)` on SQL `NULL`.
    ///
    /// # Errors
    /// Returns an error if `index` is out of bounds or the cell cannot be decoded as `i32`.
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => i32::from_value_ref(value).map(Some),
        }
    }

    /// Fast-path typed `i64` getter returning `Ok(None)` on SQL `NULL`.
    ///
    /// # Errors
    /// Returns an error if `index` is out of bounds or the cell cannot be decoded as `i64`.
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => i64::from_value_ref(value).map(Some),
        }
    }

    /// Fast-path typed `f32` getter returning `Ok(None)` on SQL `NULL`.
    ///
    /// # Errors
    /// Returns an error if `index` is out of bounds or the cell cannot be decoded as `f32`.
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => f32::from_value_ref(value).map(Some),
        }
    }

    /// Fast-path typed `f64` getter returning `Ok(None)` on SQL `NULL`.
    ///
    /// # Errors
    /// Returns an error if `index` is out of bounds or the cell cannot be decoded as `f64`.
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => f64::from_value_ref(value).map(Some),
        }
    }

    /// Fast-path zero-copy `&str` getter returning `Ok(None)` on SQL `NULL`.
    ///
    /// # Errors
    /// Returns an error if `index` is out of bounds or the cell is not a UTF-8 string.
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => <&str>::from_value_ref(value).map(Some),
        }
    }

    /// Fast-path zero-copy `&[u8]` getter returning `Ok(None)` on SQL `NULL`.
    ///
    /// # Errors
    /// Returns an error if `index` is out of bounds or the cell is not binary bytes.
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => <&[u8]>::from_value_ref(value).map(Some),
        }
    }

    /// Materializes every column of this row into an owned `Vec<Value>`.
    ///
    /// # Errors
    /// Returns an error if any column fails to decode.
    fn to_owned_values(&self) -> Result<Vec<Value>> {
        let len = self.len();
        let mut values = Vec::with_capacity(len);
        for index in 0..len {
            values.push(self.get_ref(index)?.to_owned());
        }
        Ok(values)
    }
}

/// Extension methods for typed zero-copy access on any [`Row`] (concrete or `&dyn Row`).
pub trait RowExt: Row {
    /// Decodes the column at 0-based `index` into `T` via [`FromSql`].
    ///
    /// # Errors
    /// Returns an error if `index` is out of bounds or type conversion fails.
    #[inline]
    fn get<'a, T: FromSql<'a>>(&'a self, index: usize) -> Result<T> {
        T::from_row_at(self, index)
    }

    /// Returns a zero-copy [`ValueRef`] for the column matching `name`.
    ///
    /// # Errors
    /// Returns an error if no column matches `name` or decoding fails.
    #[inline]
    fn get_ref_by_name(&self, name: &str) -> Result<ValueRef<'_>> {
        let index = self
            .schema()
            .index_of(name)
            .ok_or_else(|| Error::decode(format!("column not found: {name}")))?;
        self.get_ref(index)
    }

    /// Decodes the column matching `name` into `T` via [`FromSql`].
    ///
    /// # Errors
    /// Returns an error if no column matches `name` or type conversion fails.
    #[inline]
    fn get_by_name<'a, T: FromSql<'a>>(&'a self, name: &str) -> Result<T> {
        let index = self
            .schema()
            .index_of(name)
            .ok_or_else(|| Error::decode(format!("column not found: {name}")))?;
        T::from_row_at(self, index)
    }

    /// Decodes this entire row into `T` via [`FromRow`].
    ///
    /// Statically monomorphized when called on concrete row types and dynamically dispatched when
    /// called on `&dyn Row`.
    ///
    /// # Errors
    /// Returns an error if any field fails to decode.
    #[inline]
    fn decode<'a, T: FromRow<'a>>(&'a self) -> Result<T> {
        T::from_row(self)
    }
}

impl<R: Row + ?Sized> RowExt for R {}

/// Trait for zero-copy decoding of a Rust type from a SQL [`Row`] cell or dynamic [`ValueRef`].
///
/// Built-in scalar and borrowed-slice implementations call [`Row`]'s typed fast-path getters
/// directly, completely bypassing [`ValueRef`] construction and enum dispatch on hot scans.
pub trait FromSql<'a>: Sized {
    /// Decodes a possibly-NULL column value at `index`, returning `Ok(None)` for SQL `NULL`.
    ///
    /// # Errors
    /// Returns an error if `index` is out of bounds or the value cannot be decoded as `Self`.
    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        match row.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => Self::from_value_ref(value).map(Some),
        }
    }

    /// Decodes a non-NULL column value at `index`.
    ///
    /// # Errors
    /// Returns an error if `index` is out of bounds, the cell is `NULL`, or decoding fails.
    #[inline]
    fn from_row_at<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Self> {
        Self::from_row_opt(row, index)?
            .ok_or_else(|| Error::decode(format!("unexpected NULL at column {index}")))
    }

    /// Decodes `Self` from a dynamic [`ValueRef`].
    ///
    /// # Errors
    /// Returns an error when `value` cannot be represented as `Self`.
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self>;
}

/// Trait for decoding a typed Rust struct or tuple from any [`Row`] (concrete or `&dyn Row`).
pub trait FromRow<'a>: Sized {
    /// Decodes `Self` from `row`.
    ///
    /// # Errors
    /// Returns an error if any required column is missing or fails to decode.
    fn from_row<R: Row + ?Sized>(row: &'a R) -> Result<Self>;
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

#[cold]
#[inline(never)]
pub(crate) fn col_oob(index: usize) -> Error {
    Error::decode(format!("column index {index} out of bounds"))
}

#[inline]
pub(crate) fn slice_is_null(values: &[Value], index: usize) -> Result<bool> {
    values
        .get(index)
        .map(Value::is_null)
        .ok_or_else(|| col_oob(index))
}

#[inline]
pub(crate) fn slice_get_bool(values: &[Value], index: usize) -> Result<Option<bool>> {
    match values.get(index).ok_or_else(|| col_oob(index))? {
        Value::Null => Ok(None),
        Value::Bool(v) => Ok(Some(*v)),
        other => bool::from_value_ref(other.as_ref()).map(Some),
    }
}

#[inline]
pub(crate) fn slice_get_i32(values: &[Value], index: usize) -> Result<Option<i32>> {
    match values.get(index).ok_or_else(|| col_oob(index))? {
        Value::Null => Ok(None),
        Value::I32(v) => Ok(Some(*v)),
        other => i32::from_value_ref(other.as_ref()).map(Some),
    }
}

#[inline]
pub(crate) fn slice_get_i64(values: &[Value], index: usize) -> Result<Option<i64>> {
    match values.get(index).ok_or_else(|| col_oob(index))? {
        Value::Null => Ok(None),
        Value::I64(v) => Ok(Some(*v)),
        Value::I32(v) => Ok(Some(i64::from(*v))),
        other => i64::from_value_ref(other.as_ref()).map(Some),
    }
}

#[inline]
pub(crate) fn slice_get_f32(values: &[Value], index: usize) -> Result<Option<f32>> {
    match values.get(index).ok_or_else(|| col_oob(index))? {
        Value::Null => Ok(None),
        Value::F32(v) => Ok(Some(*v)),
        other => f32::from_value_ref(other.as_ref()).map(Some),
    }
}

#[inline]
pub(crate) fn slice_get_f64(values: &[Value], index: usize) -> Result<Option<f64>> {
    match values.get(index).ok_or_else(|| col_oob(index))? {
        Value::Null => Ok(None),
        Value::F64(v) => Ok(Some(*v)),
        Value::F32(v) => Ok(Some(f64::from(*v))),
        other => f64::from_value_ref(other.as_ref()).map(Some),
    }
}

#[inline]
pub(crate) fn slice_get_str(values: &[Value], index: usize) -> Result<Option<&str>> {
    match values.get(index).ok_or_else(|| col_oob(index))? {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.as_str())),
        other => Err(type_mismatch("&str", &other.as_ref())),
    }
}

#[inline]
pub(crate) fn slice_get_bytes(values: &[Value], index: usize) -> Result<Option<&[u8]>> {
    match values.get(index).ok_or_else(|| col_oob(index))? {
        Value::Null => Ok(None),
        Value::Bytes(b) => Ok(Some(b.as_slice())),
        other => Err(type_mismatch("&[u8]", &other.as_ref())),
    }
}

impl Row for OwnedRow {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn len(&self) -> usize {
        self.values.len()
    }

    #[inline]
    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.values
            .get(index)
            .map(Value::as_ref)
            .ok_or_else(|| col_oob(index))
    }

    #[inline]
    fn is_null(&self, index: usize) -> Result<bool> {
        slice_is_null(&self.values, index)
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        slice_get_bool(&self.values, index)
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        slice_get_i32(&self.values, index)
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        slice_get_i64(&self.values, index)
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        slice_get_f32(&self.values, index)
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        slice_get_f64(&self.values, index)
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        slice_get_str(&self.values, index)
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        slice_get_bytes(&self.values, index)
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

    #[inline]
    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.values
            .get(index)
            .map(Value::as_ref)
            .ok_or_else(|| col_oob(index))
    }

    #[inline]
    fn is_null(&self, index: usize) -> Result<bool> {
        slice_is_null(self.values, index)
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        slice_get_bool(self.values, index)
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        slice_get_i32(self.values, index)
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        slice_get_i64(self.values, index)
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        slice_get_f32(self.values, index)
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        slice_get_f64(self.values, index)
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        slice_get_str(self.values, index)
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        slice_get_bytes(self.values, index)
    }
}

#[cold]
#[inline(never)]
fn type_mismatch(expected: &str, value: &ValueRef<'_>) -> Error {
    Error::decode(format!("expected {expected}, got {value:?}"))
}

#[cold]
#[inline(never)]
fn map_int_err<E: std::fmt::Display>(error: E) -> Error {
    Error::decode(error.to_string())
}

impl<'a> FromSql<'a> for ValueRef<'a> {
    #[inline]
    fn from_row_at<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Self> {
        row.get_ref(index)
    }

    #[inline]
    fn from_value_ref(value: Self) -> Result<Self> {
        Ok(value)
    }
}

impl<'a> FromSql<'a> for Value {
    #[inline]
    fn from_row_at<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Self> {
        row.get_ref(index).map(ValueRef::into_owned)
    }

    #[inline]
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        Ok(value.into_owned())
    }
}

impl<'a, T: FromSql<'a>> FromSql<'a> for Option<T> {
    #[inline]
    fn from_row_at<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Self> {
        T::from_row_opt(row, index)
    }

    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        T::from_row_opt(row, index).map(Some)
    }

    #[inline]
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        if value.is_null() {
            Ok(None)
        } else {
            T::from_value_ref(value).map(Some)
        }
    }
}

impl<'a> FromSql<'a> for bool {
    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        row.get_bool(index)
    }

    #[inline]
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

macro_rules! impl_from_sql_int {
    ($target:ty) => {
        impl<'a> FromSql<'a> for $target {
            #[inline]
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

impl_from_sql_int!(i8);
impl_from_sql_int!(i16);
impl_from_sql_int!(i128);
impl_from_sql_int!(isize);
impl_from_sql_int!(u8);
impl_from_sql_int!(u16);
impl_from_sql_int!(u32);
impl_from_sql_int!(u64);
impl_from_sql_int!(u128);
impl_from_sql_int!(usize);

impl<'a> FromSql<'a> for i32 {
    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        row.get_i32(index)
    }

    #[inline]
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::I32(v) => Ok(v),
            ValueRef::I8(v) => Ok(Self::from(v)),
            ValueRef::I16(v) => Ok(Self::from(v)),
            ValueRef::I64(v) => Self::try_from(v).map_err(map_int_err),
            ValueRef::I128(v) => Self::try_from(v).map_err(map_int_err),
            ValueRef::U8(v) => Ok(Self::from(v)),
            ValueRef::U16(v) => Ok(Self::from(v)),
            ValueRef::U32(v) => Self::try_from(v).map_err(map_int_err),
            ValueRef::U64(v) => Self::try_from(v).map_err(map_int_err),
            ValueRef::U128(v) => Self::try_from(v).map_err(map_int_err),
            other => Err(type_mismatch("i32", &other)),
        }
    }
}

impl<'a> FromSql<'a> for i64 {
    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        row.get_i64(index)
    }

    #[inline]
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::I64(v) => Ok(v),
            ValueRef::I8(v) => Ok(Self::from(v)),
            ValueRef::I16(v) => Ok(Self::from(v)),
            ValueRef::I32(v) => Ok(Self::from(v)),
            ValueRef::I128(v) => Self::try_from(v).map_err(map_int_err),
            ValueRef::U8(v) => Ok(Self::from(v)),
            ValueRef::U16(v) => Ok(Self::from(v)),
            ValueRef::U32(v) => Ok(Self::from(v)),
            ValueRef::U64(v) => Self::try_from(v).map_err(map_int_err),
            ValueRef::U128(v) => Self::try_from(v).map_err(map_int_err),
            other => Err(type_mismatch("i64", &other)),
        }
    }
}

impl<'a> FromSql<'a> for f32 {
    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        row.get_f32(index)
    }

    #[inline]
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

impl<'a> FromSql<'a> for f64 {
    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        row.get_f64(index)
    }

    #[inline]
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

impl<'a> FromSql<'a> for &'a str {
    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        row.get_str(index)
    }

    #[inline]
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Str(v) | ValueRef::Json(v) => Ok(v),
            other => Err(type_mismatch("&str", &other)),
        }
    }
}

impl<'a> FromSql<'a> for String {
    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        Ok(row.get_str(index)?.map(str::to_owned))
    }

    #[inline]
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Str(v) | ValueRef::Json(v) => Ok(v.to_string()),
            other => Err(type_mismatch("String", &other)),
        }
    }
}

impl<'a> FromSql<'a> for Cow<'a, str> {
    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        Ok(row.get_str(index)?.map(Cow::Borrowed))
    }

    #[inline]
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Str(v) | ValueRef::Json(v) => Ok(Cow::Borrowed(v)),
            other => Err(type_mismatch("Cow<str>", &other)),
        }
    }
}

impl<'a> FromSql<'a> for &'a [u8] {
    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        row.get_bytes(index)
    }

    #[inline]
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Bytes(v) => Ok(v),
            other => Err(type_mismatch("&[u8]", &other)),
        }
    }
}

impl<'a> FromSql<'a> for Vec<u8> {
    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        Ok(row.get_bytes(index)?.map(<[u8]>::to_vec))
    }

    #[inline]
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Bytes(v) => Ok(v.to_vec()),
            other => Err(type_mismatch("Vec<u8>", &other)),
        }
    }
}

impl<'a> FromSql<'a> for Cow<'a, [u8]> {
    #[inline]
    fn from_row_opt<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Option<Self>> {
        Ok(row.get_bytes(index)?.map(Cow::Borrowed))
    }

    #[inline]
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Bytes(v) => Ok(Cow::Borrowed(v)),
            other => Err(type_mismatch("Cow<[u8]>", &other)),
        }
    }
}

impl<'a> FromSql<'a> for Decimal {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Decimal(v) => Ok(v),
            ValueRef::Str(s) => s
                .parse()
                .map_err(|e| Error::decode(format!("invalid decimal {s}: {e}"))),
            other => Err(type_mismatch("Decimal", &other)),
        }
    }
}

impl<'a> FromSql<'a> for Date {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Date(v) => Ok(v),
            ValueRef::Str(s) => s
                .parse()
                .map_err(|e| Error::decode(format!("invalid date {s}: {e}"))),
            other => Err(type_mismatch("Date", &other)),
        }
    }
}

impl<'a> FromSql<'a> for Time {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Time(v) => Ok(v),
            ValueRef::Str(s) => s
                .parse()
                .map_err(|e| Error::decode(format!("invalid time {s}: {e}"))),
            other => Err(type_mismatch("Time", &other)),
        }
    }
}

impl<'a> FromSql<'a> for DateTime {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::DateTime(v) => Ok(v),
            ValueRef::Timestamp(ts) => Ok(jiff::tz::Offset::UTC.to_datetime(ts)),
            ValueRef::Str(s) => s
                .parse()
                .map_err(|e| Error::decode(format!("invalid datetime {s}: {e}"))),
            other => Err(type_mismatch("DateTime", &other)),
        }
    }
}

impl<'a> FromSql<'a> for jiff::Timestamp {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Timestamp(ts) => Ok(ts),
            ValueRef::DateTime(dt) => jiff::tz::Offset::UTC
                .to_timestamp(dt)
                .map_err(|e| Error::decode(format!("invalid datetime {dt}: {e}"))),
            ValueRef::Str(s) => s
                .parse()
                .map_err(|e| Error::decode(format!("invalid timestamp {s}: {e}"))),
            other => Err(type_mismatch("Timestamp", &other)),
        }
    }
}

impl<'a> FromSql<'a> for Uuid {
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Uuid(v) => Ok(v),
            ValueRef::Str(s) => s
                .parse()
                .map_err(|e| Error::decode(format!("invalid uuid {s}: {e}"))),
            other => Err(type_mismatch("Uuid", &other)),
        }
    }
}

impl<'a> FromSql<'a> for &'a [Value] {
    #[inline]
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Array(items) => Ok(items),
            other => Err(type_mismatch("&[Value]", &other)),
        }
    }
}

impl<'a> FromSql<'a> for &'a IndexMap<Value, Value> {
    #[inline]
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Map(map) => Ok(map),
            other => Err(type_mismatch("&IndexMap<Value, Value>", &other)),
        }
    }
}

impl<'a, K, V> FromSql<'a> for IndexMap<K, V>
where
    K: FromSql<'a> + Eq + Hash,
    V: FromSql<'a>,
{
    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Map(entries) => {
                let mut map = Self::with_capacity(entries.len());
                for (k, v) in entries {
                    map.insert(
                        K::from_value_ref(k.as_ref())?,
                        V::from_value_ref(v.as_ref())?,
                    );
                }
                Ok(map)
            }
            other => Err(type_mismatch("IndexMap", &other)),
        }
    }
}

#[cfg(feature = "json")]
impl<'a> FromSql<'a> for serde_json::Value {
    fn from_row_at<R: Row + ?Sized>(row: &'a R, index: usize) -> Result<Self> {
        Self::from_value_ref(row.get_ref(index)?)
    }

    fn from_value_ref(value: ValueRef<'a>) -> Result<Self> {
        match value {
            ValueRef::Json(raw) => serde_json::from_str(raw)
                .map_err(|err| Error::decode(format!("invalid JSON value: {err}"))),
            other => serde_json::to_value(other)
                .map_err(|err| Error::decode(format!("failed to convert value to JSON: {err}"))),
        }
    }
}

macro_rules! impl_from_row_tuple {
    ($(($idx:tt, $name:ident)),+ $(,)?) => {
        impl<'a, $($name: FromSql<'a>),+> FromRow<'a> for ($($name,)+) {
            #[inline]
            fn from_row<R: Row + ?Sized>(row: &'a R) -> Result<Self> {
                Ok(($(
                    $name::from_row_at(row, $idx)?,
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
    fn test_nulls_conversions_and_type_mismatches() -> Result<()> {
        let row = OwnedRow::new(
            ResultSchema::from_names(["null", "small", "id", "float", "text", "bytes"]),
            vec![
                Value::Null,
                Value::I8(1),
                Value::I32(2),
                Value::F32(3.5),
                Value::String("abc".to_string()),
                Value::Bytes(vec![4, 5]),
            ],
        );
        assert_eq!(row.get_bool(0)?, None);
        assert_eq!(row.get_i32(0)?, None);
        assert_eq!(row.get_i64(0)?, None);
        assert_eq!(row.get_f32(0)?, None);
        assert_eq!(row.get_f64(0)?, None);
        assert_eq!(row.get_bytes(0)?, None);
        assert_eq!(row.get::<ValueRef<'_>>(0)?, ValueRef::Null);
        assert_eq!(row.get::<Option<Option<i32>>>(0)?, Some(None));
        assert!(row.get::<i32>(0).is_err());
        assert!(row.get_by_name::<i32>("missing").is_err());
        assert!(row.is_null(row.len()).is_err());
        assert!(row.get::<bool>(1)?);
        assert_eq!(row.get::<i32>(1)?, 1);
        assert_eq!(row.get::<i64>(2)?, 2);
        assert_eq!(row.get::<f32>(1)?.to_bits(), 1f32.to_bits());
        assert_eq!(row.get::<f64>(1)?.to_bits(), 1f64.to_bits());
        assert_eq!(row.get::<f64>(3)?.to_bits(), 3.5f64.to_bits());
        assert!(row.get_str(2).is_err());
        assert!(row.get_bytes(2).is_err());
        assert!(matches!(row.get::<Cow<'_, str>>(4)?, Cow::Borrowed("abc")));
        assert!(matches!(
            row.get::<Cow<'_, [u8]>>(5)?,
            Cow::Borrowed([4, 5])
        ));
        assert_eq!(row.get::<Vec<u8>>(5)?, [4, 5]);
        Ok(())
    }

    #[cfg(feature = "json")]
    #[test]
    fn test_invalid_json_decoding() {
        assert!(serde_json::Value::from_value_ref(ValueRef::Json("{")).is_err());
        let invalid_key = Value::Array(vec![Value::I32(1)]);
        let map = IndexMap::from([(invalid_key, Value::Null)]);
        assert!(serde_json::Value::from_value_ref(ValueRef::Map(&map)).is_err());
    }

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
        assert!(dyn_row.is_null(2)?);
        assert!(!dyn_row.is_null(0)?);

        let tuple: (i64, &str, Option<&str>) = dyn_row.decode()?;
        assert_eq!(tuple, (42, "Alice", None));

        // Concrete row static decode
        let tuple2: (i64, &str, Option<&str>) = row.decode()?;
        assert_eq!(tuple2, (42, "Alice", None));
        Ok(())
    }

    #[derive(Debug)]
    struct DefaultLenRow {
        schema: Arc<ResultSchema>,
        value: Value,
    }

    impl Row for DefaultLenRow {
        fn schema(&self) -> &ResultSchema {
            &self.schema
        }

        fn get_ref(&self, _index: usize) -> Result<ValueRef<'_>> {
            Ok(self.value.as_ref())
        }
    }

    #[test]
    fn test_owned_row_and_slice_row_methods() -> Result<()> {
        let schema =
            ResultSchema::from_names(["id", "name", "flag", "score", "f32v", "bin", "i32v"]);
        let values = vec![
            Value::I64(1),
            Value::String("Bob".to_string()),
            Value::Bool(true),
            Value::F64(2.5),
            Value::F32(1.5),
            Value::Bytes(vec![9, 8]),
            Value::I32(7),
        ];

        let slice_row = SliceRow::new(&schema, &values);
        assert_eq!(slice_row.schema().len(), 7);
        assert_eq!(slice_row.len(), 7);
        assert!(!slice_row.is_empty());
        assert_eq!(slice_row.get_ref(0)?, ValueRef::I64(1));
        assert_eq!(slice_row.get_ref_by_name("name")?, ValueRef::Str("Bob"));
        assert!(slice_row.get::<bool>(2)?);
        assert_eq!(slice_row.get::<f64>(3)?.to_bits(), 2.5f64.to_bits());
        assert_eq!(slice_row.get::<f32>(4)?.to_bits(), 1.5f32.to_bits());
        assert_eq!(slice_row.get::<&[u8]>(5)?, &[9, 8]);
        assert_eq!(slice_row.get::<i32>(6)?, 7);
        assert!(!slice_row.is_null(0)?);
        assert!(slice_row.get_ref(99).is_err());
        assert!(slice_row.get_ref_by_name("missing").is_err());
        assert_eq!(slice_row.to_owned_values()?, values);
        let decoded: (i64, String) = slice_row.decode()?;
        assert_eq!(decoded, (1, "Bob".to_string()));

        verify_owned_row(&schema, &values)?;
        verify_default_row(schema)?;
        Ok(())
    }

    fn verify_owned_row(schema: &Arc<ResultSchema>, values: &[Value]) -> Result<()> {
        let owned = OwnedRow::new(Arc::clone(schema), values.to_vec());
        assert_eq!(owned.values(), values);
        assert_eq!(owned.len(), 7);
        assert!(!owned.is_empty());
        assert!(owned.get::<bool>(2)?);
        assert_eq!(owned.get::<f64>(3)?.to_bits(), 2.5f64.to_bits());
        assert_eq!(owned.get::<f32>(4)?.to_bits(), 1.5f32.to_bits());
        assert_eq!(owned.get::<&[u8]>(5)?, &[9, 8]);
        assert_eq!(owned.get::<i32>(6)?, 7);
        assert!(owned.get_ref(99).is_err());
        assert_eq!(owned.into_values(), values);

        let empty_owned = OwnedRow::new(ResultSchema::empty(), Vec::new());
        assert!(empty_owned.is_empty());
        Ok(())
    }

    fn verify_default_row(schema: Arc<ResultSchema>) -> Result<()> {
        let mut default_row = DefaultLenRow {
            schema,
            value: Value::Null,
        };
        assert_eq!(default_row.len(), 7);
        assert!(!default_row.is_empty());
        assert_eq!(default_row.get_ref(0)?, ValueRef::Null);
        assert!(default_row.is_null(0)?);
        assert_eq!(default_row.get_bool(0)?, None);
        assert_eq!(default_row.get_i32(0)?, None);
        assert_eq!(default_row.get_i64(0)?, None);
        assert_eq!(default_row.get_f32(0)?, None);
        assert_eq!(default_row.get_f64(0)?, None);
        assert_eq!(default_row.get_str(0)?, None);
        assert_eq!(default_row.get_bytes(0)?, None);
        default_row.value = Value::I8(1);
        assert_eq!(default_row.get_bool(0)?, Some(true));
        assert_eq!(default_row.get_i32(0)?, Some(1));
        assert_eq!(default_row.get_f32(0)?, Some(1.0));
        assert_eq!(default_row.get_f64(0)?, Some(1.0));
        Ok(())
    }

    #[test]
    fn test_from_sql_value_option_and_bool() -> Result<()> {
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
    fn test_from_sql_floats() -> Result<()> {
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
        T: for<'a> FromSql<'a> + PartialEq + Debug + TryFrom<u8>,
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
    fn test_from_sql_all_integers() -> Result<()> {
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
    fn test_from_sql_strings_bytes_and_collections() -> Result<()> {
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
        assert_eq!(
            Cow::<[u8]>::from_value_ref(ValueRef::Bytes(b"xy"))?,
            Cow::Borrowed(&b"xy"[..])
        );
        assert!(Cow::<[u8]>::from_value_ref(ValueRef::I32(1)).is_err());

        let arr = [Value::I32(1), Value::I32(2)];
        assert_eq!(<&[Value]>::from_value_ref(ValueRef::Array(&arr))?, &arr);
        assert!(<&[Value]>::from_value_ref(ValueRef::I32(1)).is_err());

        let mut map = IndexMap::new();
        map.insert(Value::String("a".to_string()), Value::I32(1));
        assert_eq!(
            <&IndexMap<Value, Value>>::from_value_ref(ValueRef::Map(&map))?,
            &map
        );
        assert!(<&IndexMap<Value, Value>>::from_value_ref(ValueRef::I32(1)).is_err());

        let decoded_map = IndexMap::<&str, i32>::from_value_ref(ValueRef::Map(&map))?;
        assert_eq!(decoded_map.get("a"), Some(&1));
        assert!(IndexMap::<&str, i32>::from_value_ref(ValueRef::I32(1)).is_err());
        Ok(())
    }

    #[test]
    fn test_from_sql_temporal_and_uuid() -> Result<()> {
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
    fn test_from_sql_timestamp() -> Result<()> {
        let dt = DateTime::constant(2025, 6, 7, 12, 34, 56, 0);
        assert!(jiff::Timestamp::from_value_ref(ValueRef::DateTime(DateTime::MAX)).is_err());
        let ts = jiff::tz::Offset::UTC.to_timestamp(dt)?;
        assert_eq!(DateTime::from_value_ref(ValueRef::Timestamp(ts))?, dt);
        assert_eq!(
            jiff::Timestamp::from_value_ref(ValueRef::Timestamp(ts))?,
            ts
        );
        assert_eq!(jiff::Timestamp::from_value_ref(ValueRef::DateTime(dt))?, ts);
        assert_eq!(
            jiff::Timestamp::from_value_ref(ValueRef::Str("2025-06-07T12:34:56Z"))?,
            ts
        );
        assert!(jiff::Timestamp::from_value_ref(ValueRef::Str("bad-ts")).is_err());
        assert!(jiff::Timestamp::from_value_ref(ValueRef::Bool(true)).is_err());
        Ok(())
    }

    #[test]
    fn test_from_row_all_tuple_arities() -> Result<()> {
        let names: Vec<String> = (0..12).map(|i| format!("c{i}")).collect();
        let schema = ResultSchema::from_names(names);
        let values: Vec<Value> = (0..12).map(Value::I32).collect();
        let row = OwnedRow::new(schema, values);
        let r: &dyn Row = &row;

        assert_eq!(r.decode::<(i32,)>()?, (0,));
        assert_eq!(r.decode::<(i32, i32)>()?, (0, 1));
        assert_eq!(r.decode::<(i32, i32, i32)>()?, (0, 1, 2));
        assert_eq!(r.decode::<(i32, i32, i32, i32)>()?, (0, 1, 2, 3));
        assert_eq!(r.decode::<(i32, i32, i32, i32, i32)>()?, (0, 1, 2, 3, 4));
        assert_eq!(
            r.decode::<(i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5)
        );
        assert_eq!(
            r.decode::<(i32, i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5, 6)
        );
        assert_eq!(
            r.decode::<(i32, i32, i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5, 6, 7)
        );
        assert_eq!(
            r.decode::<(i32, i32, i32, i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5, 6, 7, 8)
        );
        assert_eq!(
            r.decode::<(i32, i32, i32, i32, i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5, 6, 7, 8, 9)
        );
        assert_eq!(
            r.decode::<(i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10)
        );
        assert_eq!(
            r.decode::<(i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32, i32)>()?,
            (0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11)
        );
        Ok(())
    }
}
