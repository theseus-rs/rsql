use crate::value::{Value, ValueRef};
use jiff::civil::{Date, DateTime, Time};
use rust_decimal::Decimal;
use smallvec::SmallVec;
use std::borrow::Cow;
use uuid::Uuid;

/// Trait for types that can be passed as a zero-copy SQL parameter.
///
/// Unlike the legacy `to_value(&self) -> Value` API, `as_value_ref` borrows `&str`, `String`,
/// `&[u8]`, `Vec<u8>`, and `Value` directly without cloning or allocating.
pub trait ToSql: Send + Sync {
    /// Borrow this value as a [`ValueRef`] for use as a SQL parameter.
    fn as_value_ref(&self) -> ValueRef<'_>;
}

/// Stack-allocated parameter buffer for up to 8 parameters (zero heap allocation on common OLTP
/// queries; spills to the heap only for > 8 parameters).
pub type ParamRefs<'a> = SmallVec<[ValueRef<'a>; 8]>;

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
    fn as_value_ref(&self) -> ValueRef<'_> {
        self.as_ref()
    }
}

impl ToSql for ValueRef<'_> {
    fn as_value_ref(&self) -> ValueRef<'_> {
        self.clone()
    }
}

impl ToSql for bool {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Bool(*self)
    }
}

impl ToSql for i8 {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::I8(*self)
    }
}

impl ToSql for i16 {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::I16(*self)
    }
}

impl ToSql for i32 {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::I32(*self)
    }
}

impl ToSql for i64 {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::I64(*self)
    }
}

impl ToSql for i128 {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::I128(*self)
    }
}

impl ToSql for isize {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::I64(*self as i64)
    }
}

impl ToSql for u8 {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::U8(*self)
    }
}

impl ToSql for u16 {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::U16(*self)
    }
}

impl ToSql for u32 {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::U32(*self)
    }
}

impl ToSql for u64 {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::U64(*self)
    }
}

impl ToSql for u128 {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::U128(*self)
    }
}

impl ToSql for usize {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::U64(*self as u64)
    }
}

impl ToSql for f32 {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::F32(*self)
    }
}

impl ToSql for f64 {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::F64(*self)
    }
}

impl ToSql for str {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Str(self)
    }
}

impl ToSql for String {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Str(self.as_str())
    }
}

impl ToSql for Cow<'_, str> {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Str(self.as_ref())
    }
}

impl ToSql for [u8] {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Bytes(self)
    }
}

impl ToSql for Vec<u8> {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Bytes(self.as_slice())
    }
}

impl ToSql for Decimal {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Decimal(*self)
    }
}

impl ToSql for Date {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Date(*self)
    }
}

impl ToSql for Time {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Time(*self)
    }
}

impl ToSql for DateTime {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::DateTime(*self)
    }
}

impl ToSql for Uuid {
    fn as_value_ref(&self) -> ValueRef<'_> {
        ValueRef::Uuid(*self)
    }
}

impl<T: ToSql> ToSql for Option<T> {
    fn as_value_ref(&self) -> ValueRef<'_> {
        match self {
            Some(v) => v.as_value_ref(),
            None => ValueRef::Null,
        }
    }
}

impl<T: ToSql + ?Sized> ToSql for &T {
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
        assert_eq!(refs.len(), 4);
        assert_eq!(refs[0], ValueRef::I64(42));
        assert_eq!(refs[1], ValueRef::Str("hello"));
        assert_eq!(refs[2], ValueRef::Bytes(&[1, 2, 3]));
        assert_eq!(refs[3], ValueRef::Null);
        // Verify pointer identity (zero copy)
        if let ValueRef::Str(borrowed) = refs[1] {
            assert_eq!(borrowed.as_ptr(), s.as_ptr());
        }
        if let ValueRef::Bytes(borrowed) = refs[2] {
            assert_eq!(borrowed.as_ptr(), b.as_ptr());
        }
    }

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
        let dec_val = Decimal::new(1234, 2);
        let date_val = Date::constant(2025, 3, 15);
        let time_val = Time::constant(10, 20, 30, 0);
        let dt_val = DateTime::constant(2025, 3, 15, 10, 20, 30, 0);
        let uuid_val = Uuid::nil();
        let some_val = Some(99i32);
        let none_val: Option<i32> = None;
        let ref_to_i32 = &i32_val;

        // > 8 params also exercises SmallVec heap spill
        let params: [&dyn ToSql; 30] = [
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
}
