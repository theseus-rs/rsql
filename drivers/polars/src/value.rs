use indexmap::IndexMap;
use jiff::civil::{Date, DateTime, Time};
use jiff::tz::Offset;
use jiff::{SignedDuration, Span, Timestamp};
use polars::datatypes::{AnyValue, DataType, TimeUnit};
use rsql_driver::{DataType as RsqlDataType, Value};

pub trait ToValue {
    fn to_value(&self) -> Value;
}

pub(crate) fn polars_date_to_jiff(days: i32) -> Option<Date> {
    let span = Span::new().try_days(i64::from(days)).ok()?;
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

pub(crate) fn polars_timestamp_to_jiff(value: i64, unit: TimeUnit) -> Option<Timestamp> {
    match unit {
        TimeUnit::Nanoseconds => Timestamp::from_nanosecond(i128::from(value)).ok(),
        TimeUnit::Microseconds => Timestamp::from_microsecond(value).ok(),
        TimeUnit::Milliseconds => Timestamp::from_millisecond(value).ok(),
    }
}

pub(crate) fn polars_datetime_to_jiff(value: i64, unit: TimeUnit) -> Option<DateTime> {
    let timestamp = polars_timestamp_to_jiff(value, unit)?;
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
        DataType::Datetime(_, _) => RsqlDataType::DateTime,
        DataType::List(_) | DataType::Array(_, _) => RsqlDataType::Array,
        DataType::Struct(_) => RsqlDataType::Map,
        _ => RsqlDataType::Str,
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
            AnyValue::Datetime(ts, unit, None) | AnyValue::DatetimeOwned(ts, unit, None) => {
                polars_datetime_to_jiff(*ts, *unit).map_or(Value::Null, Value::DateTime)
            }
            AnyValue::Datetime(ts, unit, Some(_)) | AnyValue::DatetimeOwned(ts, unit, Some(_)) => {
                polars_timestamp_to_jiff(*ts, *unit).map_or(Value::Null, Value::Timestamp)
            }
            AnyValue::Float32(v) => Value::F32(*v),
            AnyValue::Float64(v) => Value::F64(*v),
            AnyValue::Int8(v) => Value::I8(*v),
            AnyValue::Int16(v) => Value::I16(*v),
            AnyValue::Int32(v) => Value::I32(*v),
            AnyValue::Int64(v) => Value::I64(*v),
            AnyValue::List(series) | AnyValue::Array(series, _) => {
                let mut values = Vec::with_capacity(series.len());
                for value in series.iter() {
                    values.push(value.to_value());
                }
                Value::Array(values)
            }
            AnyValue::Categorical(_, _)
            | AnyValue::CategoricalOwned(_, _)
            | AnyValue::Enum(_, _)
            | AnyValue::EnumOwned(_, _) => self
                .get_str()
                .map_or(Value::Null, |v| Value::String(v.to_string())),
            AnyValue::Decimal(_, _, scale) if *scale > 38 => Value::Null,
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

        // Out-of-range date and time fall back to Null without panicking
        assert_eq!(polars_date_to_jiff(7_000_000), None);
        assert_eq!(polars_date_to_jiff(7_304_485), None);
        assert_eq!(polars_date_to_jiff(-7_304_485), None);
        assert_eq!(polars_date_to_jiff(i32::MAX), None);
        assert_eq!(polars_date_to_jiff(i32::MIN), None);
        assert_eq!(AnyValue::Date(7_000_000).to_value(), Value::Null);
        assert_eq!(AnyValue::Date(i32::MAX).to_value(), Value::Null);
        assert_eq!(AnyValue::Date(i32::MIN).to_value(), Value::Null);
        assert_eq!(polars_date_to_jiff(0), Some(civil::date(1970, 1, 1)));
        assert_eq!(polars_date_to_jiff(-1), Some(civil::date(1969, 12, 31)));
        assert_eq!(polars_date_to_jiff(18628), Some(civil::date(2021, 1, 1)));
        assert_eq!(polars_time_to_jiff(i64::MIN), None);
        assert_eq!(polars_time_to_jiff(-1), None);
        assert_eq!(polars_time_to_jiff(86_400_000_000_000), None);
        assert_eq!(AnyValue::Time(i64::MAX).to_value(), Value::Null);
        assert_eq!(AnyValue::Time(i64::MIN).to_value(), Value::Null);
        assert_eq!(
            polars_timestamp_to_jiff(i64::MAX, TimeUnit::Milliseconds),
            None
        );
        assert_eq!(
            polars_timestamp_to_jiff(i64::MIN, TimeUnit::Milliseconds),
            None
        );
        assert_eq!(
            polars_datetime_to_jiff(i64::MAX, TimeUnit::Milliseconds),
            None
        );
        assert_eq!(
            polars_datetime_to_jiff(i64::MIN, TimeUnit::Milliseconds),
            None
        );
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
            polars_dtype_to_rsql(&DataType::Array(Box::new(DataType::Date), 1)),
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
    fn test_array_out_of_range_temporal_values_convert_safely() {
        let bad_date = Series::new("d".into(), &[i32::MAX])
            .cast(&DataType::Date)
            .expect("date");
        let bad_dt = Series::new("dt".into(), &[i64::MAX])
            .cast(&DataType::Datetime(TimeUnit::Milliseconds, None))
            .expect("dt");
        let bad_time = Series::new("t".into(), &[-1i64])
            .cast(&DataType::Time)
            .expect("time");

        assert_eq!(
            AnyValue::Array(bad_date.clone(), 1).to_value(),
            Value::Array(vec![Value::Null])
        );
        assert_eq!(
            AnyValue::Array(bad_dt.clone(), 1).to_value(),
            Value::Array(vec![Value::Null])
        );
        assert_eq!(
            AnyValue::Array(bad_time.clone(), 1).to_value(),
            Value::Array(vec![Value::Null])
        );

        // Nested AnyValue::Array inside StructOwned and List must also convert without panicking
        let fields = vec![
            Field::new(
                PlSmallStr::from("d"),
                DataType::Array(Box::new(DataType::Date), 1),
            ),
            Field::new(
                PlSmallStr::from("dt"),
                DataType::Array(
                    Box::new(DataType::Datetime(TimeUnit::Milliseconds, None)),
                    1,
                ),
            ),
            Field::new(
                PlSmallStr::from("t"),
                DataType::Array(Box::new(DataType::Time), 1),
            ),
        ];
        let values = vec![
            AnyValue::Array(bad_date, 1),
            AnyValue::Array(bad_dt, 1),
            AnyValue::Array(bad_time, 1),
        ];
        let struct_av = AnyValue::StructOwned(Box::new((values, fields)));
        let mut expected_map = IndexMap::new();
        expected_map.insert(
            Value::String("d".to_string()),
            Value::Array(vec![Value::Null]),
        );
        expected_map.insert(
            Value::String("dt".to_string()),
            Value::Array(vec![Value::Null]),
        );
        expected_map.insert(
            Value::String("t".to_string()),
            Value::Array(vec![Value::Null]),
        );
        assert_eq!(struct_av.to_value(), Value::map(expected_map));

        // Nested Categorical / Enum and oversized Decimal scale must not panic
        assert_eq!(AnyValue::Decimal(1, 38, 39).to_value(), Value::Null);
    }
}
