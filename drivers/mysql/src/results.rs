use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use futures_util::Stream;
use jiff::civil::{Date, DateTime, Time};
use rsql_driver::Error::{IoError, UnsupportedColumnType};
use rsql_driver::{ColumnInfo, DataType, QueryResult, Result, ResultSchema, Row, Value, ValueRef};
use sqlx::mysql::{MySqlColumn, MySqlRow};
use sqlx::{Column, Decode, Row as SqlxRow, Type, TypeInfo, ValueRef as SqlxValueRef};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

pub(crate) type MySqlRowStream<'c> =
    Pin<Box<dyn Stream<Item = core::result::Result<MySqlRow, sqlx::Error>> + Send + 'c>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MySqlColKind {
    Null,
    Bool,
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    F32,
    F64,
    Decimal,
    Text,
    RawText,
    Bytes,
    Date,
    Time,
    DateTime,
    Timestamp,
    Json,
    Fallback,
}

impl MySqlColKind {
    const fn needs_extra_buffer(self) -> bool {
        matches!(self, Self::Json)
    }
}

pub(crate) fn classify_mysql_type(type_name: &str) -> (DataType, MySqlColKind) {
    match type_name {
        "NULL" => (DataType::Null, MySqlColKind::Null),
        "BOOLEAN" => (DataType::Bool, MySqlColKind::Bool),
        "TINYINT" => (DataType::I8, MySqlColKind::I8),
        "SMALLINT" => (DataType::I16, MySqlColKind::I16),
        "MEDIUMINT" | "INT" => (DataType::I32, MySqlColKind::I32),
        "BIGINT" => (DataType::I64, MySqlColKind::I64),
        "TINYINT UNSIGNED" => (DataType::U8, MySqlColKind::U8),
        "SMALLINT UNSIGNED" | "YEAR" => (DataType::U16, MySqlColKind::U16),
        "MEDIUMINT UNSIGNED" | "INT UNSIGNED" => (DataType::U32, MySqlColKind::U32),
        "BIGINT UNSIGNED" | "BIT" => (DataType::U64, MySqlColKind::U64),
        "FLOAT" => (DataType::F32, MySqlColKind::F32),
        "DOUBLE" => (DataType::F64, MySqlColKind::F64),
        "DECIMAL" => (DataType::Decimal, MySqlColKind::Decimal),
        "VARCHAR" | "CHAR" | "TEXT" | "TINYTEXT" | "MEDIUMTEXT" | "LONGTEXT" | "ENUM" => {
            (DataType::Str, MySqlColKind::Text)
        }
        "SET" => (DataType::Str, MySqlColKind::RawText),
        "VARBINARY" | "BINARY" | "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB" | "GEOMETRY"
        | "VECTOR" => (DataType::Bytes, MySqlColKind::Bytes),
        "DATE" => (DataType::Date, MySqlColKind::Date),
        "TIME" => (DataType::Time, MySqlColKind::Time),
        "DATETIME" => (DataType::DateTime, MySqlColKind::DateTime),
        "TIMESTAMP" => (DataType::DateTime, MySqlColKind::Timestamp),
        "JSON" => (DataType::Map, MySqlColKind::Json),
        _ => (DataType::Unknown, MySqlColKind::Fallback),
    }
}

pub(crate) fn build_schema_and_decoders(
    columns: &[MySqlColumn],
    nullable: Option<&[Option<bool>]>,
) -> (Arc<ResultSchema>, Arc<[MySqlColKind]>, bool) {
    let mut infos = Vec::with_capacity(columns.len());
    let mut decoders = Vec::with_capacity(columns.len());
    let mut has_extras = false;

    for (idx, column) in columns.iter().enumerate() {
        let type_info = column.type_info();
        let native_type = type_info.name();
        let (data_type, kind) = if <&str as Type<sqlx::MySql>>::compatible(type_info) {
            (DataType::Str, MySqlColKind::Text)
        } else {
            classify_mysql_type(native_type)
        };
        if kind.needs_extra_buffer() {
            has_extras = true;
        }
        let is_nullable = nullable.and_then(|slice| slice.get(idx).copied().flatten());
        infos.push(ColumnInfo::with_type(
            column.name(),
            data_type,
            native_type,
            is_nullable,
        ));
        decoders.push(kind);
    }

    (ResultSchema::new(infos), decoders.into(), has_extras)
}

#[derive(Debug)]
struct MySqlRowView {
    row: MySqlRow,
    schema: Arc<ResultSchema>,
    decoders: Arc<[MySqlColKind]>,
    extras: Vec<Option<Value>>,
}

impl MySqlRowView {
    fn new(
        row: MySqlRow,
        schema: Arc<ResultSchema>,
        decoders: Arc<[MySqlColKind]>,
        has_extras: bool,
    ) -> Result<Self> {
        let mut view = Self {
            row,
            schema,
            decoders,
            extras: Vec::new(),
        };
        if has_extras {
            view.populate_extras()?;
        }
        Ok(view)
    }

    fn replace_row(&mut self, row: MySqlRow, has_extras: bool) -> Result<()> {
        self.row = row;
        if has_extras {
            self.populate_extras()?;
        }
        Ok(())
    }

    fn populate_extras(&mut self) -> Result<()> {
        let len = self.decoders.len();
        if self.extras.len() != len {
            self.extras.resize_with(len, || None);
        }
        for (idx, kind) in self.decoders.iter().enumerate() {
            if matches!(kind, MySqlColKind::Json) {
                let val = decode_opt::<serde_json::Value>(&self.row, idx)?
                    .map_or(Value::Null, Value::from);
                if let Some(slot) = self.extras.get_mut(idx) {
                    *slot = Some(val);
                }
            }
        }
        Ok(())
    }
}

impl Row for MySqlRowView {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn len(&self) -> usize {
        self.decoders.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let kind = *self.decoders.get(index).ok_or_else(|| {
            rsql_driver::Error::Decode(format!("column index {index} out of bounds"))
        })?;

        match kind {
            MySqlColKind::Null => Ok(ValueRef::Null),
            MySqlColKind::Bool => {
                Ok(decode_opt::<bool>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Bool))
            }
            MySqlColKind::I8 => {
                Ok(decode_opt::<i8>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::I8))
            }
            MySqlColKind::I16 => {
                Ok(decode_opt::<i16>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::I16))
            }
            MySqlColKind::I32 => {
                Ok(decode_opt::<i32>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::I32))
            }
            MySqlColKind::I64 => {
                Ok(decode_opt::<i64>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::I64))
            }
            MySqlColKind::U8 => {
                Ok(decode_opt::<u8>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::U8))
            }
            MySqlColKind::U16 => {
                Ok(decode_opt::<u16>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::U16))
            }
            MySqlColKind::U32 => {
                Ok(decode_opt::<u32>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::U32))
            }
            MySqlColKind::U64 => {
                Ok(decode_opt::<u64>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::U64))
            }
            MySqlColKind::F32 => {
                Ok(decode_opt::<f32>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::F32))
            }
            MySqlColKind::F64 => {
                Ok(decode_opt::<f64>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::F64))
            }
            MySqlColKind::Decimal => Ok(decode_opt::<rust_decimal::Decimal>(&self.row, index)?
                .map_or(ValueRef::Null, ValueRef::Decimal)),
            MySqlColKind::Text => {
                Ok(decode_opt::<&str>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Str))
            }
            MySqlColKind::RawText => Ok(self
                .row
                .try_get_unchecked::<Option<&str>, usize>(index)
                .map_err(|error| IoError(error.to_string()))?
                .map_or(ValueRef::Null, ValueRef::Str)),
            MySqlColKind::Bytes => {
                Ok(decode_opt::<&[u8]>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Bytes))
            }
            MySqlColKind::Date => Ok(decode_opt::<NaiveDate>(&self.row, index)?
                .and_then(naive_date_to_jiff)
                .map_or(ValueRef::Null, ValueRef::Date)),
            MySqlColKind::Time => Ok(decode_opt::<NaiveTime>(&self.row, index)?
                .and_then(naive_time_to_jiff)
                .map_or(ValueRef::Null, ValueRef::Time)),
            MySqlColKind::DateTime => Ok(decode_opt::<NaiveDateTime>(&self.row, index)?
                .and_then(naive_date_time_to_jiff)
                .map_or(ValueRef::Null, ValueRef::DateTime)),
            MySqlColKind::Timestamp => Ok(decode_opt::<chrono::DateTime<Utc>>(&self.row, index)?
                .and_then(|dt| naive_date_time_to_jiff(dt.naive_utc()))
                .map_or(ValueRef::Null, ValueRef::DateTime)),
            MySqlColKind::Json => Ok(self
                .extras
                .get(index)
                .and_then(Option::as_ref)
                .map_or(ValueRef::Null, Value::as_ref)),
            MySqlColKind::Fallback => decode_fallback(&self.row, &self.schema, index),
        }
    }
}

/// Streaming query result for the `MySQL` (`sqlx`) driver holding at most one active `MySqlRow`.
pub struct MySqlQueryResult<'c> {
    schema: Arc<ResultSchema>,
    decoders: Arc<[MySqlColKind]>,
    has_extras: bool,
    stream: Option<MySqlRowStream<'c>>,
    prefetched: Option<MySqlRow>,
    active: Option<MySqlRowView>,
}

impl std::fmt::Debug for MySqlQueryResult<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MySqlQueryResult")
            .field("schema", &self.schema)
            .field("has_prefetched", &self.prefetched.is_some())
            .field("has_active", &self.active.is_some())
            .finish_non_exhaustive()
    }
}

impl<'c> MySqlQueryResult<'c> {
    pub(crate) const fn new(
        schema: Arc<ResultSchema>,
        decoders: Arc<[MySqlColKind]>,
        has_extras: bool,
        prefetched: Option<MySqlRow>,
        stream: Option<MySqlRowStream<'c>>,
    ) -> Self {
        Self {
            schema,
            decoders,
            has_extras,
            stream,
            prefetched,
            active: None,
        }
    }

    fn set_active_row(&mut self, row: MySqlRow) -> Result<()> {
        if self.decoders.is_empty() && !row.columns().is_empty() {
            let (schema, decoders, has_extras) = build_schema_and_decoders(row.columns(), None);
            self.schema = schema;
            self.decoders = decoders;
            self.has_extras = has_extras;
            self.active = None;
        }
        if let Some(view) = &mut self.active {
            view.replace_row(row, self.has_extras)
        } else {
            let view = MySqlRowView::new(
                row,
                Arc::clone(&self.schema),
                Arc::clone(&self.decoders),
                self.has_extras,
            )?;
            self.active = Some(view);
            Ok(())
        }
    }
}

impl QueryResult for MySqlQueryResult<'_> {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(row) = this.prefetched.take() {
            return match this.set_active_row(row) {
                Ok(()) => Poll::Ready(Ok(true)),
                Err(err) => {
                    this.active = None;
                    this.stream = None;
                    Poll::Ready(Err(err))
                }
            };
        }

        let Some(stream) = &mut this.stream else {
            this.active = None;
            return Poll::Ready(Ok(false));
        };

        match stream.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(row))) => match this.set_active_row(row) {
                Ok(()) => Poll::Ready(Ok(true)),
                Err(err) => {
                    this.active = None;
                    this.stream = None;
                    Poll::Ready(Err(err))
                }
            },
            Poll::Ready(Some(Err(err))) => {
                this.active = None;
                this.stream = None;
                Poll::Ready(Err(crate::driver::map_sqlx_error(&err)))
            }
            Poll::Ready(None) => {
                this.active = None;
                this.stream = None;
                Poll::Ready(Ok(false))
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.active.as_ref().map(|view| view as &dyn Row)
    }
}

fn decode_opt<'r, T>(row: &'r MySqlRow, index: usize) -> Result<Option<T>>
where
    T: Decode<'r, sqlx::MySql> + Type<sqlx::MySql>,
{
    row.try_get::<Option<T>, usize>(index)
        .map_err(|error| IoError(error.to_string()))
}

fn decode_fallback<'r>(
    row: &'r MySqlRow,
    schema: &ResultSchema,
    index: usize,
) -> Result<ValueRef<'r>> {
    let raw = row
        .try_get_raw(index)
        .map_err(|error| IoError(error.to_string()))?;
    if raw.is_null() {
        return Ok(ValueRef::Null);
    }

    if let Ok(Some(v)) = row.try_get::<Option<&str>, usize>(index) {
        Ok(ValueRef::Str(v))
    } else if let Ok(Some(v)) = row.try_get::<Option<&[u8]>, usize>(index) {
        Ok(ValueRef::Bytes(v))
    } else if let Ok(Some(v)) = row.try_get::<Option<i64>, usize>(index) {
        Ok(ValueRef::I64(v))
    } else if let Ok(Some(v)) = row.try_get::<Option<u64>, usize>(index) {
        Ok(ValueRef::U64(v))
    } else if let Ok(Some(v)) = row.try_get::<Option<f64>, usize>(index) {
        Ok(ValueRef::F64(v))
    } else if let Ok(Some(v)) = row.try_get::<Option<rust_decimal::Decimal>, usize>(index) {
        Ok(ValueRef::Decimal(v))
    } else if let Ok(Some(v)) = row.try_get::<Option<bool>, usize>(index) {
        Ok(ValueRef::Bool(v))
    } else {
        let col = schema.column(index);
        Err(UnsupportedColumnType {
            column_name: col.map_or_else(String::new, |c| c.name().to_string()),
            column_type: col.map_or_else(String::new, |c| c.native_type().to_string()),
        })
    }
}

fn naive_date_to_jiff(date: NaiveDate) -> Option<Date> {
    let year = i16::try_from(date.year()).ok()?;
    let month = i8::try_from(date.month()).ok()?;
    let day = i8::try_from(date.day()).ok()?;
    Date::new(year, month, day).ok()
}

fn naive_time_to_jiff(time: NaiveTime) -> Option<Time> {
    let hour = i8::try_from(time.hour()).ok()?;
    let minute = i8::try_from(time.minute()).ok()?;
    let second = i8::try_from(time.second()).ok()?;
    let nanosecond = i32::try_from(time.nanosecond()).ok()?;
    Time::new(hour, minute, second, nanosecond).ok()
}

fn naive_date_time_to_jiff(date_time: NaiveDateTime) -> Option<DateTime> {
    let date = naive_date_to_jiff(date_time.date())?;
    let time = naive_time_to_jiff(date_time.time())?;
    Some(DateTime::from_parts(date, time))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use rsql_driver::QueryResultExt;

    #[test]
    fn test_classify_mysql_type_all_variants() {
        let cases = [
            ("NULL", DataType::Null, MySqlColKind::Null, false),
            ("BOOLEAN", DataType::Bool, MySqlColKind::Bool, false),
            ("TINYINT", DataType::I8, MySqlColKind::I8, false),
            ("SMALLINT", DataType::I16, MySqlColKind::I16, false),
            ("MEDIUMINT", DataType::I32, MySqlColKind::I32, false),
            ("INT", DataType::I32, MySqlColKind::I32, false),
            ("BIGINT", DataType::I64, MySqlColKind::I64, false),
            ("TINYINT UNSIGNED", DataType::U8, MySqlColKind::U8, false),
            ("SMALLINT UNSIGNED", DataType::U16, MySqlColKind::U16, false),
            ("YEAR", DataType::U16, MySqlColKind::U16, false),
            (
                "MEDIUMINT UNSIGNED",
                DataType::U32,
                MySqlColKind::U32,
                false,
            ),
            ("INT UNSIGNED", DataType::U32, MySqlColKind::U32, false),
            ("BIGINT UNSIGNED", DataType::U64, MySqlColKind::U64, false),
            ("BIT", DataType::U64, MySqlColKind::U64, false),
            ("FLOAT", DataType::F32, MySqlColKind::F32, false),
            ("DOUBLE", DataType::F64, MySqlColKind::F64, false),
            ("DECIMAL", DataType::Decimal, MySqlColKind::Decimal, false),
            ("VARCHAR", DataType::Str, MySqlColKind::Text, false),
            ("CHAR", DataType::Str, MySqlColKind::Text, false),
            ("TEXT", DataType::Str, MySqlColKind::Text, false),
            ("TINYTEXT", DataType::Str, MySqlColKind::Text, false),
            ("MEDIUMTEXT", DataType::Str, MySqlColKind::Text, false),
            ("LONGTEXT", DataType::Str, MySqlColKind::Text, false),
            ("ENUM", DataType::Str, MySqlColKind::Text, false),
            ("SET", DataType::Str, MySqlColKind::RawText, false),
            ("VARBINARY", DataType::Bytes, MySqlColKind::Bytes, false),
            ("BINARY", DataType::Bytes, MySqlColKind::Bytes, false),
            ("BLOB", DataType::Bytes, MySqlColKind::Bytes, false),
            ("TINYBLOB", DataType::Bytes, MySqlColKind::Bytes, false),
            ("MEDIUMBLOB", DataType::Bytes, MySqlColKind::Bytes, false),
            ("LONGBLOB", DataType::Bytes, MySqlColKind::Bytes, false),
            ("GEOMETRY", DataType::Bytes, MySqlColKind::Bytes, false),
            ("VECTOR", DataType::Bytes, MySqlColKind::Bytes, false),
            ("DATE", DataType::Date, MySqlColKind::Date, false),
            ("TIME", DataType::Time, MySqlColKind::Time, false),
            (
                "DATETIME",
                DataType::DateTime,
                MySqlColKind::DateTime,
                false,
            ),
            (
                "TIMESTAMP",
                DataType::DateTime,
                MySqlColKind::Timestamp,
                false,
            ),
            ("JSON", DataType::Map, MySqlColKind::Json, true),
            ("CUSTOM", DataType::Unknown, MySqlColKind::Fallback, false),
        ];

        for (type_name, expected_dt, expected_kind, expected_extra) in cases {
            let (dt, kind) = classify_mysql_type(type_name);
            assert_eq!(dt, expected_dt, "type {type_name}");
            assert_eq!(kind, expected_kind, "type {type_name}");
            assert_eq!(kind.needs_extra_buffer(), expected_extra);
        }
    }

    #[test]
    fn test_build_schema_and_decoders_empty() {
        let (schema, decoders, has_extras) = build_schema_and_decoders(&[], None);
        assert!(schema.is_empty());
        assert!(decoders.is_empty());
        assert!(!has_extras);
    }

    #[test]
    fn test_naive_temporal_conversions() {
        let valid_date = NaiveDate::from_ymd_opt(2024, 3, 15);
        assert_eq!(
            valid_date.and_then(naive_date_to_jiff),
            Some(Date::constant(2024, 3, 15))
        );
        let huge_date = NaiveDate::from_ymd_opt(40_000, 1, 1);
        assert_eq!(huge_date.and_then(naive_date_to_jiff), None);

        let valid_time = NaiveTime::from_hms_nano_opt(9, 8, 7, 123_456_789);
        assert_eq!(
            valid_time.and_then(naive_time_to_jiff),
            Some(Time::constant(9, 8, 7, 123_456_789))
        );
        let leap_time = NaiveTime::from_hms_nano_opt(23, 59, 59, 1_500_000_000);
        assert_eq!(leap_time.and_then(naive_time_to_jiff), None);

        if let (Some(d), Some(t)) = (valid_date, valid_time) {
            assert_eq!(
                naive_date_time_to_jiff(NaiveDateTime::new(d, t)),
                Some(DateTime::constant(2024, 3, 15, 9, 8, 7, 123_456_789))
            );
        }
        if let (Some(d), Some(t)) = (huge_date, valid_time) {
            assert_eq!(naive_date_time_to_jiff(NaiveDateTime::new(d, t)), None);
        }
        if let (Some(d), Some(t)) = (valid_date, leap_time) {
            assert_eq!(naive_date_time_to_jiff(NaiveDateTime::new(d, t)), None);
        }
    }

    #[tokio::test]
    async fn test_mysql_query_result_empty_and_error_streams() -> Result<()> {
        let mut empty = MySqlQueryResult::new(
            ResultSchema::from_names(["id"]),
            Arc::from([MySqlColKind::I32]),
            false,
            None,
            None,
        );
        assert_eq!(empty.schema().len(), 1);
        assert!(empty.current_row().is_none());
        assert!(format!("{empty:?}").contains("MySqlQueryResult"));
        assert!(empty.next().await?.is_none());

        let err_stream: MySqlRowStream<'static> = Box::pin(stream::iter([Err(
            sqlx::Error::Protocol("stream broken".to_string()),
        )]));
        let mut failing = MySqlQueryResult::new(
            ResultSchema::empty(),
            Arc::from([]),
            false,
            None,
            Some(err_stream),
        );
        assert!(failing.next().await.is_err());
        assert!(failing.next().await?.is_none());

        let finished_stream: MySqlRowStream<'static> = Box::pin(stream::empty());
        let mut drained = MySqlQueryResult::new(
            ResultSchema::empty(),
            Arc::from([]),
            false,
            None,
            Some(finished_stream),
        );
        assert!(drained.next().await?.is_none());
        Ok(())
    }
}
