use indexmap::IndexMap;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::Offset;
use jiff::{SignedDuration, Timestamp, ToSpan};
use polars::datatypes::{AnyValue, DataType, TimeUnit};
use rsql_driver::{ArrayRef, DataType as RsqlDataType, MapRef, Value, ValueRef};

pub trait ToValue {
    fn to_value(&self) -> Value;
}

pub(crate) fn polars_date_to_jiff(days: i32) -> Option<Date> {
    let span = i64::from(days).days();
    Date::new(1970, 1, 1).ok()?.checked_add(span).ok()
}

pub(crate) fn polars_time_to_jiff(nanos: i64) -> Option<Time> {
    let seconds = nanos.div_euclid(1_000_000_000);
    let nanoseconds = nanos.rem_euclid(1_000_000_000);
    let time = Time::new(0, 0, 0, 0).ok()?;
    let time = time.checked_add(SignedDuration::from_secs(seconds)).ok()?;
    time.checked_add(SignedDuration::from_nanos(nanoseconds))
        .ok()
}

pub(crate) fn polars_datetime_to_jiff(value: i64, unit: TimeUnit) -> Option<DateTime> {
    let timestamp = match unit {
        TimeUnit::Nanoseconds => Timestamp::from_nanosecond(i128::from(value)).ok()?,
        TimeUnit::Microseconds => Timestamp::from_microsecond(value).ok()?,
        TimeUnit::Milliseconds => Timestamp::from_millisecond(value).ok()?,
    };
    Some(Offset::UTC.to_datetime(timestamp))
}

pub(crate) const fn polars_dtype_to_rsql(dtype: &DataType) -> RsqlDataType {
    match dtype {
        DataType::Null => RsqlDataType::Null,
        DataType::Boolean => RsqlDataType::Bool,
        DataType::Int8 => RsqlDataType::I8,
        DataType::Int16 => RsqlDataType::I16,
        DataType::Int32 => RsqlDataType::I32,
        DataType::Int64 => RsqlDataType::I64,
        DataType::UInt8 => RsqlDataType::U8,
        DataType::UInt16 => RsqlDataType::U16,
        DataType::UInt32 => RsqlDataType::U32,
        DataType::UInt64 => RsqlDataType::U64,
        DataType::Float32 => RsqlDataType::F32,
        DataType::Float64 => RsqlDataType::F64,
        DataType::Binary | DataType::BinaryOffset => RsqlDataType::Bytes,
        DataType::Date => RsqlDataType::Date,
        DataType::Time => RsqlDataType::Time,
        DataType::Datetime(_, None) => RsqlDataType::DateTime,
        DataType::List(_) => RsqlDataType::Array,
        DataType::Struct(_) => RsqlDataType::Map,
        _ => RsqlDataType::Str,
    }
}

pub(crate) fn any_value_to_value_ref<'a>(value: &AnyValue<'a>) -> ValueRef<'a> {
    match value {
        AnyValue::Boolean(v) => ValueRef::Bool(*v),
        AnyValue::Binary(v) => ValueRef::Bytes(v),
        AnyValue::Date(days) => polars_date_to_jiff(*days).map_or(ValueRef::Null, ValueRef::Date),
        AnyValue::Datetime(ts, unit, None) => {
            polars_datetime_to_jiff(*ts, *unit).map_or(ValueRef::Null, ValueRef::DateTime)
        }
        AnyValue::Float32(v) => ValueRef::F32(*v),
        AnyValue::Float64(v) => ValueRef::F64(*v),
        AnyValue::Int8(v) => ValueRef::I8(*v),
        AnyValue::Int16(v) => ValueRef::I16(*v),
        AnyValue::Int32(v) => ValueRef::I32(*v),
        AnyValue::Int64(v) => ValueRef::I64(*v),
        AnyValue::UInt8(v) => ValueRef::U8(*v),
        AnyValue::UInt16(v) => ValueRef::U16(*v),
        AnyValue::UInt32(v) => ValueRef::U32(*v),
        AnyValue::UInt64(v) => ValueRef::U64(*v),
        AnyValue::String(v) => ValueRef::Str(v),
        AnyValue::Time(nanos) => polars_time_to_jiff(*nanos).map_or(ValueRef::Null, ValueRef::Time),
        AnyValue::List(series) => {
            let mut values = Vec::with_capacity(series.len());
            for item in series.iter() {
                values.push(item.to_value());
            }
            ValueRef::Array(ArrayRef::Owned(values.into_boxed_slice()))
        }
        any_value @ AnyValue::Struct(_, _, fields) => {
            let mut values = Vec::with_capacity(fields.len());
            any_value._materialize_struct_av(&mut values);
            let mut map = IndexMap::with_capacity(fields.len());
            for (field, val) in fields.iter().zip(values.iter()) {
                map.insert(Value::String(field.name().to_string()), val.to_value());
            }
            ValueRef::Map(MapRef::Owned(Box::new(map)))
        }
        AnyValue::StructOwned(tuple) => {
            let values = &tuple.0;
            let fields = &tuple.1;
            let mut map = IndexMap::with_capacity(fields.len());
            for (field, val) in fields.iter().zip(values.iter()) {
                map.insert(Value::String(field.name().to_string()), val.to_value());
            }
            ValueRef::Map(MapRef::Owned(Box::new(map)))
        }
        _ => ValueRef::Null,
    }
}

impl ToValue for AnyValue<'_> {
    fn to_value(&self) -> Value {
        match self {
            AnyValue::Null => Value::Null,
            AnyValue::Boolean(v) => Value::Bool(*v),
            AnyValue::Binary(v) => Value::Bytes(v.to_vec()),
            AnyValue::BinaryOwned(v) => Value::Bytes(v.clone()),
            AnyValue::Date(days) => polars_date_to_jiff(*days).map_or(Value::Null, Value::Date),
            AnyValue::Datetime(ts, unit, None) => {
                polars_datetime_to_jiff(*ts, *unit).map_or(Value::Null, Value::DateTime)
            }
            AnyValue::Float32(v) => Value::F32(*v),
            AnyValue::Float64(v) => Value::F64(*v),
            AnyValue::Int8(v) => Value::I8(*v),
            AnyValue::Int16(v) => Value::I16(*v),
            AnyValue::Int32(v) => Value::I32(*v),
            AnyValue::Int64(v) => Value::I64(*v),
            AnyValue::List(series) => {
                let mut values = Vec::with_capacity(series.len());
                for value in series.iter() {
                    values.push(value.to_value());
                }
                Value::Array(values)
            }
            AnyValue::String(v) => Value::String((*v).to_string()),
            AnyValue::StringOwned(v) => Value::String(v.to_string()),
            any_value @ AnyValue::Struct(_, _, fields) => {
                let mut values = Vec::with_capacity(fields.len());
                any_value._materialize_struct_av(&mut values);
                let mut map = IndexMap::with_capacity(fields.len());
                for (field, value) in fields.iter().zip(values.iter()) {
                    let field_name = Value::String(field.name().to_string());
                    let value = value.to_value();
                    map.insert(field_name, value);
                }
                Value::map(map)
            }
            AnyValue::StructOwned(tuple) => {
                let values = &tuple.0;
                let fields = &tuple.1;
                let mut map = IndexMap::with_capacity(fields.len());
                for (field, value) in fields.iter().zip(values.iter()) {
                    let field_name = Value::String(field.name().to_string());
                    let value = value.to_value();
                    map.insert(field_name, value);
                }
                Value::map(map)
            }
            AnyValue::Time(nanos) => polars_time_to_jiff(*nanos).map_or(Value::Null, Value::Time),
            AnyValue::UInt8(v) => Value::U8(*v),
            AnyValue::UInt16(v) => Value::U16(*v),
            AnyValue::UInt32(v) => Value::U32(*v),
            AnyValue::UInt64(v) => Value::U64(*v),
            _ => Value::String(self.to_string()),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use jiff::civil;
    use polars::datatypes::{DataType, Field, PlSmallStr};
    use polars::prelude::NamedFrom;
    use polars::series::Series;

    #[test]
    fn test_null() {
        let any_value = AnyValue::Null;
        let value = any_value.to_value();
        assert_eq!(Value::Null, value);
    }

    #[test]
    fn test_boolean() {
        let any_value = AnyValue::Boolean(true);
        let value = any_value.to_value();
        assert_eq!(Value::Bool(true), value);
    }

    #[test]
    fn test_binary() {
        let any_value = AnyValue::Binary(&[0x01, 0x02, 0x03]);
        let value = any_value.to_value();
        assert_eq!(Value::Bytes(vec![0x01, 0x02, 0x03]), value);
    }

    #[test]
    fn test_binary_owned() {
        let any_value = AnyValue::BinaryOwned(vec![0x01, 0x02, 0x03]);
        let value = any_value.to_value();
        assert_eq!(Value::Bytes(vec![0x01, 0x02, 0x03]), value);
    }

    #[test]
    fn test_date() {
        let any_value = AnyValue::Date(18628);
        let value = any_value.to_value();
        let expected = civil::date(2021, 1, 1);
        assert_eq!(Value::Date(expected), value);
    }

    #[test]
    fn test_float32() {
        let pi = std::f32::consts::PI;
        let any_value = AnyValue::Float32(pi);
        let value = any_value.to_value();
        assert_eq!(Value::F32(pi), value);
    }

    #[test]
    fn test_float64() {
        let pi = std::f64::consts::PI;
        let any_value = AnyValue::Float64(pi);
        let value = any_value.to_value();
        assert_eq!(Value::F64(pi), value);
    }

    #[test]
    fn test_list() {
        let series = Series::new("int series".into(), &[1, 2]);
        let any_value = AnyValue::List(series);
        let value = any_value.to_value();
        assert_eq!(Value::Array(vec![Value::I32(1), Value::I32(2)]), value);
    }

    #[test]
    fn test_int8() {
        let any_value = AnyValue::Int8(8);
        let value = any_value.to_value();
        assert_eq!(Value::I8(8), value);
    }

    #[test]
    fn test_int16() {
        let any_value = AnyValue::Int16(16);
        let value = any_value.to_value();
        assert_eq!(Value::I16(16), value);
    }

    #[test]
    fn test_int32() {
        let any_value = AnyValue::Int32(32);
        let value = any_value.to_value();
        assert_eq!(Value::I32(32), value);
    }

    #[test]
    fn test_int64() {
        let any_value = AnyValue::Int64(64);
        let value = any_value.to_value();
        assert_eq!(Value::I64(64), value);
    }

    #[test]
    fn test_string() {
        let any_value = AnyValue::String("test");
        let value = any_value.to_value();
        assert_eq!(Value::String("test".to_string()), value);
    }

    #[test]
    fn test_struct_owned() {
        let fields = vec![
            Field::new(PlSmallStr::from("field1"), DataType::Int32),
            Field::new(PlSmallStr::from("field2"), DataType::String),
        ];
        let values = vec![AnyValue::Int32(42), AnyValue::String("example")];
        let any_value = AnyValue::StructOwned(Box::new((values, fields)));
        let value = any_value.to_value();
        let mut map = IndexMap::new();
        map.insert(Value::String("field1".to_string()), Value::I32(42));
        map.insert(
            Value::String("field2".to_string()),
            Value::String("example".to_string()),
        );
        let expected = Value::map(map);
        assert_eq!(expected, value);
    }

    #[test]
    fn test_time() {
        let hours = 3;
        let minutes = 25;
        let seconds = 45;
        let nanos = 678_901;
        let nanoseconds = ((hours * 3600 + minutes * 60 + seconds) * 1_000_000_000) + nanos;
        let any_value = AnyValue::Time(nanoseconds);
        let value = any_value.to_value();
        let expected = civil::time(3, 25, 45, 678_901);
        assert_eq!(Value::Time(expected), value);
    }

    #[test]
    fn test_uint8() {
        let any_value = AnyValue::UInt8(8);
        let value = any_value.to_value();
        assert_eq!(Value::U8(8), value);
    }

    #[test]
    fn test_uint16() {
        let any_value = AnyValue::UInt16(16);
        let value = any_value.to_value();
        assert_eq!(Value::U16(16), value);
    }

    #[test]
    fn test_uint32() {
        let any_value = AnyValue::UInt32(32);
        let value = any_value.to_value();
        assert_eq!(Value::U32(32), value);
    }

    #[test]
    fn test_uint64() {
        let any_value = AnyValue::UInt64(64);
        let value = any_value.to_value();
        assert_eq!(Value::U64(64), value);
    }

    #[test]
    fn test_temporal_and_fallback_to_value() {
        let millis_val = AnyValue::Datetime(1_704_067_200_000, TimeUnit::Milliseconds, None);
        assert_eq!(
            millis_val.to_value(),
            Value::DateTime(civil::datetime(2024, 1, 1, 0, 0, 0, 0))
        );

        let micros_val = AnyValue::Datetime(1_704_067_200_000_000, TimeUnit::Microseconds, None);
        assert_eq!(
            micros_val.to_value(),
            Value::DateTime(civil::datetime(2024, 1, 1, 0, 0, 0, 0))
        );

        let nanos_val = AnyValue::Datetime(1_704_067_200_000_000_000, TimeUnit::Nanoseconds, None);
        assert_eq!(
            nanos_val.to_value(),
            Value::DateTime(civil::datetime(2024, 1, 1, 0, 0, 0, 0))
        );

        let owned_str = AnyValue::StringOwned(PlSmallStr::from("owned"));
        assert_eq!(owned_str.to_value(), Value::String("owned".to_string()));

        // Borrowed Struct AnyValue from a StructChunked series
        let f1 = Series::new("a".into(), &[10i32]);
        let f2 = Series::new("b".into(), &["hello"]);
        let sc = polars::prelude::StructChunked::from_series("s".into(), 1, [f1, f2].iter())
            .expect("struct");
        let struct_series = polars::prelude::IntoSeries::into_series(sc);
        let struct_av = struct_series.get(0).expect("struct av");
        let mut expected_map = IndexMap::new();
        expected_map.insert(Value::String("a".to_string()), Value::I32(10));
        expected_map.insert(
            Value::String("b".to_string()),
            Value::String("hello".to_string()),
        );
        assert_eq!(struct_av.to_value(), Value::map(expected_map.clone()));

        // Fallback wildcard branch (Decimal / Duration)
        let dec = AnyValue::Decimal(12345, 10, 2);
        assert!(matches!(dec.to_value(), Value::String(_)));
        let dur = AnyValue::Duration(500, TimeUnit::Milliseconds);
        assert!(matches!(dur.to_value(), Value::String(_)));

        // Out-of-range date and time fall back to Null
        assert_eq!(polars_date_to_jiff(7_000_000), None);
        assert_eq!(AnyValue::Date(7_000_000).to_value(), Value::Null);
        assert_eq!(AnyValue::Time(i64::MAX).to_value(), Value::Null);
    }

    #[test]
    fn test_polars_dtype_to_rsql_all_variants() {
        assert_eq!(polars_dtype_to_rsql(&DataType::Null), RsqlDataType::Null);
        assert_eq!(polars_dtype_to_rsql(&DataType::Boolean), RsqlDataType::Bool);
        assert_eq!(polars_dtype_to_rsql(&DataType::Int8), RsqlDataType::I8);
        assert_eq!(polars_dtype_to_rsql(&DataType::Int16), RsqlDataType::I16);
        assert_eq!(polars_dtype_to_rsql(&DataType::Int32), RsqlDataType::I32);
        assert_eq!(polars_dtype_to_rsql(&DataType::Int64), RsqlDataType::I64);
        assert_eq!(polars_dtype_to_rsql(&DataType::UInt8), RsqlDataType::U8);
        assert_eq!(polars_dtype_to_rsql(&DataType::UInt16), RsqlDataType::U16);
        assert_eq!(polars_dtype_to_rsql(&DataType::UInt32), RsqlDataType::U32);
        assert_eq!(polars_dtype_to_rsql(&DataType::UInt64), RsqlDataType::U64);
        assert_eq!(polars_dtype_to_rsql(&DataType::Float32), RsqlDataType::F32);
        assert_eq!(polars_dtype_to_rsql(&DataType::Float64), RsqlDataType::F64);
        assert_eq!(polars_dtype_to_rsql(&DataType::Binary), RsqlDataType::Bytes);
        assert_eq!(
            polars_dtype_to_rsql(&DataType::BinaryOffset),
            RsqlDataType::Bytes
        );
        assert_eq!(polars_dtype_to_rsql(&DataType::Date), RsqlDataType::Date);
        assert_eq!(polars_dtype_to_rsql(&DataType::Time), RsqlDataType::Time);
        assert_eq!(
            polars_dtype_to_rsql(&DataType::Datetime(TimeUnit::Milliseconds, None)),
            RsqlDataType::DateTime
        );
        assert_eq!(
            polars_dtype_to_rsql(&DataType::Datetime(TimeUnit::Microseconds, None)),
            RsqlDataType::DateTime
        );
        assert_eq!(
            polars_dtype_to_rsql(&DataType::Datetime(TimeUnit::Nanoseconds, None)),
            RsqlDataType::DateTime
        );
        assert_eq!(
            polars_dtype_to_rsql(&DataType::List(Box::new(DataType::Int32))),
            RsqlDataType::Array
        );
        assert_eq!(
            polars_dtype_to_rsql(&DataType::Struct(vec![Field::new(
                PlSmallStr::from("x"),
                DataType::Int32
            )])),
            RsqlDataType::Map
        );
        assert_eq!(polars_dtype_to_rsql(&DataType::String), RsqlDataType::Str);
        assert_eq!(
            polars_dtype_to_rsql(&DataType::Decimal(10, 2)),
            RsqlDataType::Str
        );
        assert_eq!(
            polars_dtype_to_rsql(&DataType::Duration(TimeUnit::Milliseconds)),
            RsqlDataType::Str
        );
    }

    #[test]
    fn test_any_value_to_value_ref_all_variants() {
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Boolean(true)),
            ValueRef::Bool(true)
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Binary(&[1, 2])),
            ValueRef::Bytes(&[1, 2])
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Date(18_628)),
            ValueRef::Date(civil::date(2021, 1, 1))
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Date(7_000_000)),
            ValueRef::Null
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Datetime(
                1_704_067_200_000,
                TimeUnit::Milliseconds,
                None
            )),
            ValueRef::DateTime(civil::datetime(2024, 1, 1, 0, 0, 0, 0))
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Float32(1.5)),
            ValueRef::F32(1.5)
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Float64(2.5)),
            ValueRef::F64(2.5)
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Int8(-8)),
            ValueRef::I8(-8)
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Int16(-16)),
            ValueRef::I16(-16)
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Int32(-32)),
            ValueRef::I32(-32)
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Int64(-64)),
            ValueRef::I64(-64)
        );
        assert_eq!(any_value_to_value_ref(&AnyValue::UInt8(8)), ValueRef::U8(8));
        assert_eq!(
            any_value_to_value_ref(&AnyValue::UInt16(16)),
            ValueRef::U16(16)
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::UInt32(32)),
            ValueRef::U32(32)
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::UInt64(64)),
            ValueRef::U64(64)
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::String("hi")),
            ValueRef::Str("hi")
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Time(3_600_000_000_000)),
            ValueRef::Time(civil::time(1, 0, 0, 0))
        );
        assert_eq!(
            any_value_to_value_ref(&AnyValue::Time(i64::MAX)),
            ValueRef::Null
        );

        let list_series = Series::new("l".into(), &[1i32, 2i32]);
        assert_eq!(
            any_value_to_value_ref(&AnyValue::List(list_series)).into_owned(),
            Value::Array(vec![Value::I32(1), Value::I32(2)])
        );

        let f1 = Series::new("k".into(), &[7i32]);
        let sc = polars::prelude::StructChunked::from_series("s".into(), 1, [f1].iter())
            .expect("struct");
        let struct_series = polars::prelude::IntoSeries::into_series(sc);
        let struct_av = struct_series.get(0).expect("av");
        let mut expected_map = IndexMap::new();
        expected_map.insert(Value::String("k".to_string()), Value::I32(7));
        assert_eq!(
            any_value_to_value_ref(&struct_av).into_owned(),
            Value::map(expected_map.clone())
        );

        let owned_struct = AnyValue::StructOwned(Box::new((
            vec![AnyValue::Int32(7)],
            vec![Field::new(PlSmallStr::from("k"), DataType::Int32)],
        )));
        assert_eq!(
            any_value_to_value_ref(&owned_struct).into_owned(),
            Value::map(expected_map)
        );

        assert_eq!(any_value_to_value_ref(&AnyValue::Null), ValueRef::Null);
    }
}
