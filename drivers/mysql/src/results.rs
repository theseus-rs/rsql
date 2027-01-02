use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike, Utc};
use futures_util::Stream;
use jiff::civil::{Date, DateTime, Time};
use rsql_driver::{
    ColumnInfo, DataType, Error, FromSql, QueryResult, Result, ResultSchema, Row, TypedQueryResult,
    ValueRef,
};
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
) -> (Arc<ResultSchema>, Arc<[MySqlColKind]>) {
    let mut infos = Vec::with_capacity(columns.len());
    let mut decoders = Vec::with_capacity(columns.len());

    for (idx, column) in columns.iter().enumerate() {
        let type_info = column.type_info();
        let native_type = type_info.name();
        let (data_type, kind) = if <&str as Type<sqlx::MySql>>::compatible(type_info) {
            (DataType::Str, MySqlColKind::Text)
        } else {
            classify_mysql_type(native_type)
        };
        let is_nullable = nullable.and_then(|slice| slice.get(idx).copied().flatten());
        infos.push(ColumnInfo::with_type(
            column.name(),
            data_type,
            native_type,
            is_nullable,
        ));
        decoders.push(kind);
    }

    (ResultSchema::new(infos), decoders.into())
}

/// Concrete zero-copy row view over a `sqlx::mysql::MySqlRow`.
#[derive(Debug)]
pub struct MySqlRowView {
    row: MySqlRow,
    schema: Arc<ResultSchema>,
    decoders: Arc<[MySqlColKind]>,
}

impl MySqlRowView {
    const fn new(row: MySqlRow, schema: Arc<ResultSchema>, decoders: Arc<[MySqlColKind]>) -> Self {
        Self {
            row,
            schema,
            decoders,
        }
    }

    fn replace_row(&mut self, row: MySqlRow) {
        self.row = row;
    }

    #[inline]
    fn kind_at(&self, index: usize) -> Result<MySqlColKind> {
        self.decoders
            .get(index)
            .copied()
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))
    }

    #[inline]
    fn decode_raw_json(&self, index: usize) -> Result<Option<&str>> {
        decode_opt::<&str>(&self.row, index)
    }
}

impl Row for MySqlRowView {
    #[inline]
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    #[inline]
    fn len(&self) -> usize {
        self.decoders.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let kind = self.kind_at(index)?;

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
                .map_err(Error::decode_from)?
                .map_or(ValueRef::Null, ValueRef::Str)),
            MySqlColKind::Bytes => {
                Ok(decode_opt::<&[u8]>(&self.row, index)?.map_or(ValueRef::Null, ValueRef::Bytes))
            }
            MySqlColKind::Date => match decode_opt::<NaiveDate>(&self.row, index)? {
                Some(d) => Ok(ValueRef::Date(naive_date_to_jiff(d)?)),
                None => Ok(ValueRef::Null),
            },
            MySqlColKind::Time => match decode_opt::<NaiveTime>(&self.row, index)? {
                Some(t) => Ok(ValueRef::Time(naive_time_to_jiff(t)?)),
                None => Ok(ValueRef::Null),
            },
            MySqlColKind::DateTime => match decode_opt::<NaiveDateTime>(&self.row, index)? {
                Some(dt) => Ok(ValueRef::DateTime(naive_date_time_to_jiff(dt)?)),
                None => Ok(ValueRef::Null),
            },
            MySqlColKind::Timestamp => match decode_opt::<chrono::DateTime<Utc>>(&self.row, index)?
            {
                Some(dt) => Ok(ValueRef::DateTime(naive_date_time_to_jiff(dt.naive_utc())?)),
                None => Ok(ValueRef::Null),
            },
            MySqlColKind::Json => Ok(self
                .decode_raw_json(index)?
                .map_or(ValueRef::Null, ValueRef::Json)),
            MySqlColKind::Fallback => decode_fallback(&self.row, &self.schema, index),
        }
    }

    #[inline]
    fn is_null(&self, index: usize) -> Result<bool> {
        if self.kind_at(index)? == MySqlColKind::Null {
            return Ok(true);
        }
        let raw = self.row.try_get_raw(index).map_err(Error::decode_from)?;
        Ok(raw.is_null())
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        if self.kind_at(index)? == MySqlColKind::Bool {
            return decode_opt::<bool>(&self.row, index);
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => bool::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        match self.kind_at(index)? {
            MySqlColKind::I32 => decode_opt::<i32>(&self.row, index),
            MySqlColKind::I16 => Ok(decode_opt::<i16>(&self.row, index)?.map(i32::from)),
            MySqlColKind::I8 => Ok(decode_opt::<i8>(&self.row, index)?.map(i32::from)),
            MySqlColKind::U16 => Ok(decode_opt::<u16>(&self.row, index)?.map(i32::from)),
            MySqlColKind::U8 => Ok(decode_opt::<u8>(&self.row, index)?.map(i32::from)),
            _ => match self.get_ref(index)? {
                ValueRef::Null => Ok(None),
                value => i32::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        match self.kind_at(index)? {
            MySqlColKind::I64 => decode_opt::<i64>(&self.row, index),
            MySqlColKind::I32 => Ok(decode_opt::<i32>(&self.row, index)?.map(i64::from)),
            MySqlColKind::I16 => Ok(decode_opt::<i16>(&self.row, index)?.map(i64::from)),
            MySqlColKind::I8 => Ok(decode_opt::<i8>(&self.row, index)?.map(i64::from)),
            MySqlColKind::U32 => Ok(decode_opt::<u32>(&self.row, index)?.map(i64::from)),
            MySqlColKind::U16 => Ok(decode_opt::<u16>(&self.row, index)?.map(i64::from)),
            MySqlColKind::U8 => Ok(decode_opt::<u8>(&self.row, index)?.map(i64::from)),
            _ => match self.get_ref(index)? {
                ValueRef::Null => Ok(None),
                value => i64::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        if self.kind_at(index)? == MySqlColKind::F32 {
            return decode_opt::<f32>(&self.row, index);
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => f32::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        match self.kind_at(index)? {
            MySqlColKind::F64 => decode_opt::<f64>(&self.row, index),
            MySqlColKind::F32 => Ok(decode_opt::<f32>(&self.row, index)?.map(f64::from)),
            _ => match self.get_ref(index)? {
                ValueRef::Null => Ok(None),
                value => f64::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        match self.kind_at(index)? {
            MySqlColKind::Text => decode_opt::<&str>(&self.row, index),
            MySqlColKind::Json => self.decode_raw_json(index),
            _ => match self.get_ref(index)? {
                ValueRef::Null => Ok(None),
                value => <&str>::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        if self.kind_at(index)? == MySqlColKind::Bytes {
            return decode_opt::<&[u8]>(&self.row, index);
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => <&[u8]>::from_value_ref(value).map(Some),
        }
    }
}

/// Streaming query result for the `MySQL` (`sqlx`) driver holding at most one active `MySqlRow`.
pub struct MySqlQueryResult<'c> {
    schema: Arc<ResultSchema>,
    decoders: Arc<[MySqlColKind]>,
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
        prefetched: Option<MySqlRow>,
        stream: Option<MySqlRowStream<'c>>,
    ) -> Self {
        Self {
            schema,
            decoders,
            stream,
            prefetched,
            active: None,
        }
    }

    fn set_active_row(&mut self, row: MySqlRow) {
        if self.active.is_none()
            && !row.columns().is_empty()
            && !schema_matches_mysql_columns(&self.schema, &self.decoders, row.columns())
        {
            let (schema, decoders) = build_schema_and_decoders(row.columns(), None);
            self.schema = schema;
            self.decoders = decoders;
        }
        if let Some(view) = &mut self.active {
            view.replace_row(row);
        } else {
            self.active = Some(MySqlRowView::new(
                row,
                Arc::clone(&self.schema),
                Arc::clone(&self.decoders),
            ));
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
            this.set_active_row(row);
            return Poll::Ready(Ok(true));
        }

        let Some(stream) = &mut this.stream else {
            this.active = None;
            return Poll::Ready(Ok(false));
        };

        match stream.as_mut().poll_next(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(row))) => {
                this.set_active_row(row);
                Poll::Ready(Ok(true))
            }
            Poll::Ready(Some(Err(err))) => {
                this.active = None;
                this.stream = None;
                Poll::Ready(Err(crate::driver::map_sqlx_error(err)))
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

impl TypedQueryResult for MySqlQueryResult<'_> {
    type Row<'r>
        = MySqlRowView
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&MySqlRowView> {
        self.active.as_ref()
    }
}

fn schema_matches_mysql_columns(
    schema: &ResultSchema,
    decoders: &[MySqlColKind],
    columns: &[MySqlColumn],
) -> bool {
    if decoders.len() != columns.len() || schema.len() != columns.len() {
        return false;
    }
    schema.columns().iter().zip(columns).all(|(info, col)| {
        info.name() == col.name() && info.native_type() == col.type_info().name()
    })
}

#[inline]
fn decode_opt<'r, T>(row: &'r MySqlRow, index: usize) -> Result<Option<T>>
where
    T: Decode<'r, sqlx::MySql>,
{
    let raw = row.try_get_raw(index).map_err(Error::decode_from)?;
    if raw.is_null() {
        return Ok(None);
    }
    T::decode(raw).map(Some).map_err(Error::decode_from)
}

fn decode_fallback<'r>(
    row: &'r MySqlRow,
    schema: &ResultSchema,
    index: usize,
) -> Result<ValueRef<'r>> {
    let raw = row.try_get_raw(index).map_err(Error::decode_from)?;
    if raw.is_null() {
        return Ok(ValueRef::Null);
    }

    // MySQL represents BOOL as TINYINT(1). The typed decoder handles it;
    // fallback integer conversions also cover SQLx's boolean-compatible types.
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
    } else {
        let col = schema.column(index);
        Err(Error::unsupported_column_type(
            col.map_or_else(String::new, |c| c.name().to_string()),
            col.map_or_else(String::new, |c| c.native_type().to_string()),
        ))
    }
}

fn naive_date_to_jiff(date: NaiveDate) -> Result<Date> {
    let year = i16::try_from(date.year())
        .map_err(|error| Error::conversion(format!("MySQL date out of range ({date}): {error}")))?;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "NaiveDate month (1..=12) and day (1..=31) always fit in i8"
    )]
    let (month, day) = (date.month() as i8, date.day() as i8);
    Date::new(year, month, day)
        .map_err(|error| Error::conversion(format!("invalid MySQL date {date}: {error}")))
}

fn naive_time_to_jiff(time: NaiveTime) -> Result<Time> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_possible_wrap,
        reason = "NaiveTime h/m/s (0..=59) fit in i8 and nanosecond (0..=1_999_999_999) fits in i32"
    )]
    let (hour, minute, second, nanosecond) = (
        time.hour() as i8,
        time.minute() as i8,
        time.second() as i8,
        time.nanosecond() as i32,
    );
    Time::new(hour, minute, second, nanosecond)
        .map_err(|error| Error::conversion(format!("invalid MySQL time {time}: {error}")))
}

fn naive_date_time_to_jiff(date_time: NaiveDateTime) -> Result<DateTime> {
    let date = naive_date_to_jiff(date_time.date())?;
    let time = naive_time_to_jiff(date_time.time())?;
    Ok(DateTime::from_parts(date, time))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;
    use rsql_driver::QueryResultExt;

    #[test]
    fn test_classify_mysql_type_all_variants() {
        let cases = [
            ("NULL", DataType::Null, MySqlColKind::Null),
            ("BOOLEAN", DataType::Bool, MySqlColKind::Bool),
            ("TINYINT", DataType::I8, MySqlColKind::I8),
            ("SMALLINT", DataType::I16, MySqlColKind::I16),
            ("MEDIUMINT", DataType::I32, MySqlColKind::I32),
            ("INT", DataType::I32, MySqlColKind::I32),
            ("BIGINT", DataType::I64, MySqlColKind::I64),
            ("TINYINT UNSIGNED", DataType::U8, MySqlColKind::U8),
            ("SMALLINT UNSIGNED", DataType::U16, MySqlColKind::U16),
            ("YEAR", DataType::U16, MySqlColKind::U16),
            ("MEDIUMINT UNSIGNED", DataType::U32, MySqlColKind::U32),
            ("INT UNSIGNED", DataType::U32, MySqlColKind::U32),
            ("BIGINT UNSIGNED", DataType::U64, MySqlColKind::U64),
            ("BIT", DataType::U64, MySqlColKind::U64),
            ("FLOAT", DataType::F32, MySqlColKind::F32),
            ("DOUBLE", DataType::F64, MySqlColKind::F64),
            ("DECIMAL", DataType::Decimal, MySqlColKind::Decimal),
            ("VARCHAR", DataType::Str, MySqlColKind::Text),
            ("CHAR", DataType::Str, MySqlColKind::Text),
            ("TEXT", DataType::Str, MySqlColKind::Text),
            ("TINYTEXT", DataType::Str, MySqlColKind::Text),
            ("MEDIUMTEXT", DataType::Str, MySqlColKind::Text),
            ("LONGTEXT", DataType::Str, MySqlColKind::Text),
            ("ENUM", DataType::Str, MySqlColKind::Text),
            ("SET", DataType::Str, MySqlColKind::RawText),
            ("VARBINARY", DataType::Bytes, MySqlColKind::Bytes),
            ("BINARY", DataType::Bytes, MySqlColKind::Bytes),
            ("BLOB", DataType::Bytes, MySqlColKind::Bytes),
            ("TINYBLOB", DataType::Bytes, MySqlColKind::Bytes),
            ("MEDIUMBLOB", DataType::Bytes, MySqlColKind::Bytes),
            ("LONGBLOB", DataType::Bytes, MySqlColKind::Bytes),
            ("GEOMETRY", DataType::Bytes, MySqlColKind::Bytes),
            ("VECTOR", DataType::Bytes, MySqlColKind::Bytes),
            ("DATE", DataType::Date, MySqlColKind::Date),
            ("TIME", DataType::Time, MySqlColKind::Time),
            ("DATETIME", DataType::DateTime, MySqlColKind::DateTime),
            ("TIMESTAMP", DataType::DateTime, MySqlColKind::Timestamp),
            ("JSON", DataType::Map, MySqlColKind::Json),
            ("CUSTOM", DataType::Unknown, MySqlColKind::Fallback),
        ];

        for (type_name, expected_dt, expected_kind) in cases {
            let (dt, kind) = classify_mysql_type(type_name);
            assert_eq!(dt, expected_dt, "type {type_name}");
            assert_eq!(kind, expected_kind, "type {type_name}");
        }
    }

    #[test]
    fn test_build_schema_and_decoders_empty() {
        let (schema, decoders) = build_schema_and_decoders(&[], None);
        assert!(schema.is_empty());
        assert!(decoders.is_empty());
    }

    #[test]
    fn test_naive_temporal_conversions() {
        let valid_date = NaiveDate::from_ymd_opt(2024, 3, 15).expect("valid date");
        assert_eq!(
            naive_date_to_jiff(valid_date).expect("date"),
            Date::constant(2024, 3, 15)
        );
        let huge_date = NaiveDate::from_ymd_opt(40_000, 1, 1).expect("huge date");
        assert!(naive_date_to_jiff(huge_date).is_err());
        let over_jiff_date = NaiveDate::from_ymd_opt(15_000, 1, 1).expect("over jiff date");
        assert!(naive_date_to_jiff(over_jiff_date).is_err());

        let valid_time = NaiveTime::from_hms_nano_opt(9, 8, 7, 123_456_789).expect("valid time");
        assert_eq!(
            naive_time_to_jiff(valid_time).expect("time"),
            Time::constant(9, 8, 7, 123_456_789)
        );
        let leap_time = NaiveTime::from_hms_nano_opt(23, 59, 59, 1_500_000_000).expect("leap time");
        assert!(naive_time_to_jiff(leap_time).is_err());

        assert_eq!(
            naive_date_time_to_jiff(NaiveDateTime::new(valid_date, valid_time)).expect("datetime"),
            DateTime::constant(2024, 3, 15, 9, 8, 7, 123_456_789)
        );
        assert!(naive_date_time_to_jiff(NaiveDateTime::new(huge_date, valid_time)).is_err());
        assert!(naive_date_time_to_jiff(NaiveDateTime::new(valid_date, leap_time)).is_err());
    }

    #[tokio::test]
    async fn test_mysql_query_result_empty_and_error_streams() -> Result<()> {
        let mut empty = MySqlQueryResult::new(
            ResultSchema::from_names(["id"]),
            Arc::from([MySqlColKind::I32]),
            None,
            None,
        );
        assert_eq!(empty.schema().len(), 1);
        assert!(empty.current_row().is_none());
        assert!(empty.current_typed_row().is_none());
        assert!(format!("{empty:?}").contains("MySqlQueryResult"));
        assert!(empty.next().await?.is_none());

        let err_stream: MySqlRowStream<'static> = Box::pin(stream::iter([Err(
            sqlx::Error::Protocol("stream broken".to_string()),
        )]));
        let mut failing =
            MySqlQueryResult::new(ResultSchema::empty(), Arc::from([]), None, Some(err_stream));
        assert!(failing.next().await.is_err());
        assert!(failing.next().await?.is_none());

        let finished_stream: MySqlRowStream<'static> = Box::pin(stream::empty());
        let mut drained = MySqlQueryResult::new(
            ResultSchema::empty(),
            Arc::from([]),
            None,
            Some(finished_stream),
        );
        assert!(drained.next().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    #[cfg_attr(
        not(target_os = "linux"),
        ignore = "requires Docker with Linux containers"
    )]
    async fn test_mysql_fallback_decoders_and_schema_refresh() -> Result<()> {
        use sqlx::{Connection as _, MySqlConnection};
        use testcontainers::runners::AsyncRunner;
        let container = testcontainers_modules::mysql::Mysql::default()
            .start()
            .await
            .map_err(Error::io_from)?;
        let port = container
            .get_host_port_ipv4(3306)
            .await
            .map_err(Error::io_from)?;
        let mut conn = MySqlConnection::connect(&format!("mysql://root@127.0.0.1:{port}/mysql"))
            .await
            .map_err(Error::connection_from)?;
        let row = sqlx::query(
            "SELECT NULL, 'hello', X'FF', CAST(-7 AS SIGNED), CAST(8 AS UNSIGNED),
             1.25e0, CAST(1.25 AS DECIMAL(3,2)), DATE '2024-01-02', 'raw'",
        )
        .fetch_one(&mut conn)
        .await
        .map_err(crate::driver::map_sqlx_error)?;
        let (schema, _) = build_schema_and_decoders(row.columns(), None);
        let mut kinds = vec![MySqlColKind::Fallback; 8];
        kinds.push(MySqlColKind::RawText);
        let view = MySqlRowView::new(row, schema, kinds.into());
        assert_eq!(view.get_ref(0)?, ValueRef::Null);
        assert_eq!(view.get_ref(1)?, ValueRef::Str("hello"));
        assert_eq!(view.get_ref(2)?, ValueRef::Bytes(&[255]));
        assert_eq!(view.get_ref(3)?, ValueRef::I64(-7));
        assert_eq!(view.get_ref(4)?, ValueRef::U64(8));
        assert_eq!(view.get_ref(5)?, ValueRef::F64(1.25));
        assert_eq!(
            view.get_ref(6)?,
            ValueRef::Decimal(rust_decimal::Decimal::new(125, 2))
        );
        assert!(view.get_ref(7).is_err());
        assert_eq!(view.get_ref(8)?, ValueRef::Str("raw"));

        let mut rows =
            MySqlQueryResult::new(ResultSchema::empty(), Arc::from([]), Some(view.row), None);
        let row = rows.next().await?.expect("prefetched row");
        assert_eq!(row.len(), 9);
        assert_eq!(row.get_str(1)?, Some("hello"));
        Ok(())
    }
}
