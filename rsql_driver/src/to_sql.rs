use crate::value::{Value, ValueRef};
use indexmap::IndexMap;
use jiff::civil::{Date, DateTime, Time};
use jiff::{Timestamp, ZonedDateTime};
use rust_decimal::Decimal;
use smallvec::SmallVec;
use std::borrow::Cow;
use uuid::Uuid;

/// Trait for types that can be passed as a zero-copy SQL parameter.
///
/// `as_value_ref` borrows `&str`, `String`, `&[u8]`, `Vec<u8>`, `&[Value]`, `IndexMap`, and
/// `Value` directly as a trivially copyable [`ValueRef`] without cloning or allocating.
pub trait ToSql: Send + Sync {
    /// Borrow this value as a [`ValueRef`] for use as a SQL parameter.
    fn as_value_ref(&self) -> ValueRef<'_>;
}

/// Stack-allocated parameter buffer for up to 8 parameters (zero heap allocation on common OLTP
/// queries; spills to the heap only for > 8 parameters).
pub type ParamRefs<'a> = SmallVec<ValueRef<'a>, 8>;

/// Zero-copy, zero-allocation parameter list accepted by [`ConnectionExt`](crate::ConnectionExt)
/// and [`TypedConnectionExt`](crate::TypedConnectionExt).
///
/// Supported forms:
/// - `()` for queries without parameters (0 bytes on the stack / async future)
/// - Tuples `(T0,)` through `(T0, ..., T11)` where each element implements [`ToSql`] (exact-sized
///   stack array, zero vtables, zero heap allocations)
/// - Fixed arrays `[T; N]` / `&[T; N]` where `T: ToSql` (including `[&dyn ToSql; N]` and
///   `[ValueRef<'_>; N]`)
/// - Slices `&[T]` (including `&[&dyn ToSql]` and `&[Value]`) and `Vec<T>` / `ParamRefs<'_>`
pub trait Params {
    /// Inline stack storage or borrowed slice holding the [`ValueRef`] arguments.
    type Refs<'a>: AsRef<[ValueRef<'a>]> + Send
    where
        Self: 'a;

    /// Projects this parameter list into borrowed [`ValueRef`]s.
    fn as_value_refs(&self) -> Self::Refs<'_>;
}

impl Params for () {
    type Refs<'a> = [ValueRef<'a>; 0];

    #[inline]
    fn as_value_refs(&self) -> Self::Refs<'_> {
        []
    }
}

impl<P: Params + ?Sized> Params for &P {
    type Refs<'a>
        = P::Refs<'a>
    where
        Self: 'a;

    #[inline]
    fn as_value_refs(&self) -> Self::Refs<'_> {
        (**self).as_value_refs()
    }
}

impl<T: ToSql, const N: usize> Params for [T; N] {
    type Refs<'a>
        = [ValueRef<'a>; N]
    where
        Self: 'a;

    #[inline]
    fn as_value_refs(&self) -> Self::Refs<'_> {
        self.each_ref().map(ToSql::as_value_ref)
    }
}

impl<T: ToSql> Params for [T] {
    type Refs<'a>
        = ParamRefs<'a>
    where
        Self: 'a;

    #[inline]
    fn as_value_refs(&self) -> Self::Refs<'_> {
        let mut refs = ParamRefs::with_capacity(self.len());
        for param in self {
            refs.push(param.as_value_ref());
        }
        refs
    }
}

impl<T: ToSql> Params for Vec<T> {
    type Refs<'a>
        = ParamRefs<'a>
    where
        Self: 'a;

    #[inline]
    fn as_value_refs(&self) -> Self::Refs<'_> {
        self.as_slice().as_value_refs()
    }
}

impl Params for ParamRefs<'_> {
    type Refs<'a>
        = &'a [ValueRef<'a>]
    where
        Self: 'a;

    #[inline]
    fn as_value_refs(&self) -> Self::Refs<'_> {
        self.as_slice()
    }
}

macro_rules! impl_params_tuple {
    ($len:expr; $(($idx:tt, $name:ident)),+ $(,)?) => {
        impl<$($name: ToSql),+> Params for ($($name,)+) {
            type Refs<'a>
                = [ValueRef<'a>; $len]
            where
                Self: 'a;

            #[inline]
            fn as_value_refs(&self) -> Self::Refs<'_> {
                [$(self.$idx.as_value_ref(),)+]
            }
        }
    };
}

impl_params_tuple!(1; (0, T0));
impl_params_tuple!(2; (0, T0), (1, T1));
impl_params_tuple!(3; (0, T0), (1, T1), (2, T2));
impl_params_tuple!(4; (0, T0), (1, T1), (2, T2), (3, T3));
impl_params_tuple!(5; (0, T0), (1, T1), (2, T2), (3, T3), (4, T4));
impl_params_tuple!(6; (0, T0), (1, T1), (2, T2), (3, T3), (4, T4), (5, T5));
impl_params_tuple!(7; (0, T0), (1, T1), (2, T2), (3, T3), (4, T4), (5, T5), (6, T6));
impl_params_tuple!(8; (0, T0), (1, T1), (2, T2), (3, T3), (4, T4), (5, T5), (6, T6), (7, T7));
impl_params_tuple!(9; (0, T0), (1, T1), (2, T2), (3, T3), (4, T4), (5, T5), (6, T6), (7, T7), (8, T8));
impl_params_tuple!(10; (0, T0), (1, T1), (2, T2), (3, T3), (4, T4), (5, T5), (6, T6), (7, T7), (8, T8), (9, T9));
impl_params_tuple!(11; (0, T0), (1, T1), (2, T2), (3, T3), (4, T4), (5, T5), (6, T6), (7, T7), (8, T8), (9, T9), (10, T10));
impl_params_tuple!(12; (0, T0), (1, T1), (2, T2), (3, T3), (4, T4), (5, T5), (6, T6), (7, T7), (8, T8), (9, T9), (10, T10), (11, T11));

/// Collects a slice of [`ToSql`] trait objects into borrowed [`ValueRef`]s without cloning
/// string or byte payloads.
#[must_use]
pub fn collect_params<'a>(params: &'a [&'a dyn ToSql]) -> ParamRefs<'a> {
    let mut refs = ParamRefs::with_capacity(params.len());
    for param in params {
        refs.push(param.as_value_ref());
    }
    refs
}

/// Converts a slice of [`ToSql`] references into owned [`Value`]s (primarily for mocks/tests).
#[must_use]
pub fn to_values(params: &[&dyn ToSql]) -> Vec<Value> {
    let mut out = Vec::with_capacity(params.len());
    for param in params {
        out.push(param.as_value_ref().into_owned());
    }
    out
}

impl ToSql for Value {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        self.as_ref()
    }
}

impl ToSql for ValueRef<'_> {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        *self
    }
}

impl ToSql for bool {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Bool(*self)
    }
}

impl ToSql for i8 {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::I8(*self)
    }
}

impl ToSql for i16 {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::I16(*self)
    }
}

impl ToSql for i32 {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::I32(*self)
    }
}

impl ToSql for i64 {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::I64(*self)
    }
}

impl ToSql for i128 {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::I128(*self)
    }
}

impl ToSql for isize {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::I64(*self as i64)
    }
}

impl ToSql for u8 {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::U8(*self)
    }
}

impl ToSql for u16 {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::U16(*self)
    }
}

impl ToSql for u32 {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::U32(*self)
    }
}

impl ToSql for u64 {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::U64(*self)
    }
}

impl ToSql for u128 {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::U128(*self)
    }
}

impl ToSql for usize {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::U64(*self as u64)
    }
}

impl ToSql for f32 {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::F32(*self)
    }
}

impl ToSql for f64 {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::F64(*self)
    }
}

impl ToSql for str {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Str(self)
    }
}

impl ToSql for String {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Str(self.as_str())
    }
}

impl ToSql for Cow<'_, str> {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Str(self.as_ref())
    }
}

impl ToSql for [u8] {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Bytes(self)
    }
}

impl ToSql for Vec<u8> {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Bytes(self.as_slice())
    }
}

impl ToSql for Cow<'_, [u8]> {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Bytes(self.as_ref())
    }
}

impl ToSql for [Value] {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Array(self)
    }
}

impl ToSql for Vec<Value> {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Array(self.as_slice())
    }
}

impl ToSql for IndexMap<Value, Value> {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Map(self)
    }
}

impl ToSql for Decimal {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Decimal(*self)
    }
}

impl ToSql for Date {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Date(*self)
    }
}

impl ToSql for Time {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Time(*self)
    }
}

/// Zero-copy SQL parameter wrapper marking a borrowed JSON string so drivers bind it
/// natively as `JSON` / `JSONB` rather than plain `TEXT`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RawJson<'a>(pub &'a str);

impl ToSql for RawJson<'_> {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Json(self.0)
    }
}

#[cfg(feature = "json")]
impl ToSql for serde_json::value::RawValue {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Json(self.get())
    }
}

impl ToSql for DateTime {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::DateTime(*self)
    }
}

impl ToSql for Timestamp {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Timestamp(*self)
    }
}

impl ToSql for ZonedDateTime {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Timestamp(self.timestamp())
    }
}

impl ToSql for Uuid {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Uuid(*self)
    }
}

impl<T: ToSql> ToSql for Option<T> {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        match self {
            Some(v) => v.as_value_ref(),
            None => ValueRef::Null,
        }
    }
}

impl<T: ToSql + ?Sized> ToSql for &T {
    #[inline]
    fn as_value_ref(&self) -> ValueRef<'_> {
        (**self).as_value_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_zero_copy_param_borrowing() {
        let s = String::from("hello");
        let b = vec![1u8, 2, 3];
        let id = 42i64;
        let none: Option<i32> = None;
        let params: [&dyn ToSql; 4] = [&id, &s, &b, &none];
        let refs = collect_params(&params);
        let slice = refs.as_slice();
        assert_eq!(slice.len(), 4);
        assert_eq!(slice.first(), Some(&ValueRef::I64(42)));
        assert_eq!(slice.get(1), Some(&ValueRef::Str("hello")));
        assert_eq!(slice.get(2), Some(&ValueRef::Bytes(&[1, 2, 3])));
        assert_eq!(slice.get(3), Some(&ValueRef::Null));
        // Verify pointer identity (zero copy)
        if let Some(ValueRef::Str(borrowed)) = slice.get(1) {
            assert_eq!(borrowed.as_ptr(), s.as_ptr());
        }
        if let Some(ValueRef::Bytes(borrowed)) = slice.get(2) {
            assert_eq!(borrowed.as_ptr(), b.as_ptr());
        }
    }

    #[test]
    fn test_params_trait_zero_alloc_forms() {
        assert_eq!(().as_value_refs().as_ref(), &[]);
        assert_eq!((1i64,).as_value_refs().as_ref(), &[ValueRef::I64(1)]);
        assert_eq!(
            (1i64, "hi", None::<i32>).as_value_refs().as_ref(),
            &[ValueRef::I64(1), ValueRef::Str("hi"), ValueRef::Null]
        );
        let arr = [10i32, 20i32];
        assert_eq!(
            arr.as_value_refs().as_ref(),
            &[ValueRef::I32(10), ValueRef::I32(20)]
        );
        let slice: &[i32] = &arr;
        assert_eq!(
            slice.as_value_refs().as_ref(),
            &[ValueRef::I32(10), ValueRef::I32(20)]
        );
        let vec = vec![10i32, 20i32];
        assert_eq!(
            vec.as_value_refs().as_ref(),
            &[ValueRef::I32(10), ValueRef::I32(20)]
        );
        let pre = collect_params(&[&1i64, &"x"]);
        assert_eq!(pre.as_value_refs(), &[ValueRef::I64(1), ValueRef::Str("x")]);
        // Tuple arities up to 12
        let t12 = (1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12);
        assert_eq!(t12.as_value_refs().len(), 12);
        assert_eq!(size_of::<<() as Params>::Refs<'_>>(), 0);
    }

    #[expect(
        clippy::too_many_lines,
        reason = "exhaustively exercises every ToSql impl in one parameter list"
    )]
    #[test]
    fn test_all_to_sql_types_and_to_values() {
        let val = Value::I32(10);
        let vref = ValueRef::Str("ref");
        let b_val = true;
        let i8_val = -8i8;
        let i16_val = -16i16;
        let i32_val = -32i32;
        let i64_val = -64i64;
        let i128_val = -128i128;
        let isize_val = -1isize;
        let u8_val = 8u8;
        let u16_val = 16u16;
        let u32_val = 32u32;
        let u64_val = 64u64;
        let u128_val = 128u128;
        let usize_val = 1usize;
        let f32_val = 1.5f32;
        let f64_val = 2.5f64;
        let str_val = "borrowed";
        let string_val = String::from("owned");
        let cow_val = Cow::Borrowed("cow");
        let bytes_slice: &[u8] = b"ab";
        let bytes_vec = vec![3u8, 4];
        let cow_bytes: Cow<'_, [u8]> = Cow::Borrowed(b"cd");
        let arr_vec = vec![Value::I32(1)];
        let arr_slice: &[Value] = &arr_vec;
        let mut map_val = IndexMap::new();
        map_val.insert(Value::String("k".to_string()), Value::I32(2));
        let dec_val = Decimal::new(1234, 2);
        let date_val = Date::constant(2025, 3, 15);
        let time_val = Time::constant(10, 20, 30, 0);
        let dt_val = DateTime::constant(2025, 3, 15, 10, 20, 30, 0);
        let uuid_val = Uuid::nil();
        let some_val = Some(99i32);
        let none_val: Option<i32> = None;
        let ref_to_i32 = &i32_val;

        let params: [&dyn ToSql; 34] = [
            &val,
            &vref,
            &b_val,
            &i8_val,
            &i16_val,
            &i32_val,
            &i64_val,
            &i128_val,
            &isize_val,
            &u8_val,
            &u16_val,
            &u32_val,
            &u64_val,
            &u128_val,
            &usize_val,
            &f32_val,
            &f64_val,
            &str_val,
            &string_val,
            &cow_val,
            &bytes_slice,
            &bytes_vec,
            &cow_bytes,
            &arr_slice,
            &arr_vec,
            &map_val,
            &dec_val,
            &date_val,
            &time_val,
            &dt_val,
            &uuid_val,
            &some_val,
            &none_val,
            &ref_to_i32,
        ];

        let expected = [
            ValueRef::I32(10),
            ValueRef::Str("ref"),
            ValueRef::Bool(true),
            ValueRef::I8(-8),
            ValueRef::I16(-16),
            ValueRef::I32(-32),
            ValueRef::I64(-64),
            ValueRef::I128(-128),
            ValueRef::I64(-1),
            ValueRef::U8(8),
            ValueRef::U16(16),
            ValueRef::U32(32),
            ValueRef::U64(64),
            ValueRef::U128(128),
            ValueRef::U64(1),
            ValueRef::F32(1.5),
            ValueRef::F64(2.5),
            ValueRef::Str("borrowed"),
            ValueRef::Str("owned"),
            ValueRef::Str("cow"),
            ValueRef::Bytes(b"ab"),
            ValueRef::Bytes(&[3, 4]),
            ValueRef::Bytes(b"cd"),
            ValueRef::Array(&arr_vec),
            ValueRef::Array(&arr_vec),
            ValueRef::Map(&map_val),
            ValueRef::Decimal(dec_val),
            ValueRef::Date(date_val),
            ValueRef::Time(time_val),
            ValueRef::DateTime(dt_val),
            ValueRef::Uuid(uuid_val),
            ValueRef::I32(99),
            ValueRef::Null,
            ValueRef::I32(-32),
        ];

        let refs = collect_params(&params);
        assert_eq!(refs.as_slice(), &expected);

        let owned = to_values(&params);
        let expected_owned: Vec<Value> = expected.iter().map(ValueRef::to_owned).collect();
        assert_eq!(owned, expected_owned);
    }

    #[test]
    fn test_raw_json_timestamp_and_zoned_to_sql() -> crate::Result<()> {
        let raw = RawJson(r#"{"a":1}"#);
        assert_eq!(raw.as_value_ref(), ValueRef::Json(r#"{"a":1}"#));

        let ts: Timestamp = "2025-06-15T12:34:56.789Z"
            .parse()
            .map_err(|e: jiff::Error| crate::Error::conversion(e.to_string()))?;
        assert_eq!(ts.as_value_ref(), ValueRef::Timestamp(ts));

        let zoned = ts.to_zoned_datetime(jiff::tz::TimeZone::fixed(jiff::tz::offset(5)));
        assert_eq!(zoned.as_value_ref(), ValueRef::Timestamp(ts));
        Ok(())
    }

    #[cfg(feature = "json")]
    #[test]
    fn test_serde_raw_value_to_sql() -> crate::Result<()> {
        let boxed_raw = serde_json::value::RawValue::from_string(r#"{"b":2}"#.to_string())
            .map_err(|e| crate::Error::conversion(e.to_string()))?;
        assert_eq!(boxed_raw.as_value_ref(), ValueRef::Json(r#"{"b":2}"#));
        Ok(())
    }
}
