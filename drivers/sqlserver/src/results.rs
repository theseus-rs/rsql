use chrono::{Datelike, Timelike};
use futures_util::Stream;
use rsql_driver::{
    DataType, Error, FromSql, QueryResult, Result, ResultSchema, Row, TypedQueryResult, ValueRef,
};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use tiberius::{ColumnData, ColumnType, QueryItem, QueryStream, Row as TiberiusRow};
use uuid::Uuid;

/// Pre-resolved SQL Server column decoder resolved once from `tiberius::ColumnType`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SqlServerColKind {
    Null,
    Bool,
    U8,
    I16,
    I32,
    I64,
    IntVar,
    F32,
    F64,
    FloatVar,
    Decimal,
    Str,
    Xml,
    Bytes,
    Uuid,
    Date,
    Time,
    DateTime,
    DateTimeOffset,
    Dynamic,
}

impl SqlServerColKind {
    pub(crate) const fn from_column_type(column_type: ColumnType) -> Self {
        match column_type {
            ColumnType::Null => Self::Null,
            ColumnType::Bit | ColumnType::Bitn => Self::Bool,
            ColumnType::Int1 => Self::U8,
            ColumnType::Int2 => Self::I16,
            ColumnType::Int4 => Self::I32,
            ColumnType::Int8 => Self::I64,
            ColumnType::Intn => Self::IntVar,
            ColumnType::Float4 => Self::F32,
            ColumnType::Float8 => Self::F64,
            ColumnType::Floatn | ColumnType::Money | ColumnType::Money4 => Self::FloatVar,
            ColumnType::Decimaln | ColumnType::Numericn => Self::Decimal,
            ColumnType::BigVarChar
            | ColumnType::BigChar
            | ColumnType::NVarchar
            | ColumnType::NChar
            | ColumnType::Text
            | ColumnType::NText => Self::Str,
            ColumnType::Xml => Self::Xml,
            ColumnType::BigVarBin | ColumnType::BigBinary | ColumnType::Image | ColumnType::Udt => {
                Self::Bytes
            }
            ColumnType::Guid => Self::Uuid,
            ColumnType::Daten => Self::Date,
            ColumnType::Timen => Self::Time,
            ColumnType::Datetime
            | ColumnType::Datetime4
            | ColumnType::Datetimen
            | ColumnType::Datetime2 => Self::DateTime,
            ColumnType::DatetimeOffsetn => Self::DateTimeOffset,
            ColumnType::SSVariant => Self::Dynamic,
        }
    }
}

pub(crate) const fn tiberius_to_data_type(column_type: ColumnType) -> DataType {
    match column_type {
        ColumnType::Null => DataType::Null,
        ColumnType::Bit | ColumnType::Bitn => DataType::Bool,
        ColumnType::Int1 => DataType::U8,
        ColumnType::Int2 => DataType::I16,
        ColumnType::Int4 => DataType::I32,
        ColumnType::Int8 => DataType::I64,
        ColumnType::Float4 => DataType::F32,
        ColumnType::Float8 | ColumnType::Floatn | ColumnType::Money | ColumnType::Money4 => {
            DataType::F64
        }
        ColumnType::Decimaln | ColumnType::Numericn => DataType::Decimal,
        ColumnType::BigVarChar
        | ColumnType::BigChar
        | ColumnType::NVarchar
        | ColumnType::NChar
        | ColumnType::Text
        | ColumnType::NText
        | ColumnType::Xml => DataType::Str,
        ColumnType::BigVarBin | ColumnType::BigBinary | ColumnType::Image | ColumnType::Udt => {
            DataType::Bytes
        }
        ColumnType::Guid => DataType::Uuid,
        ColumnType::Daten => DataType::Date,
        ColumnType::Timen => DataType::Time,
        ColumnType::Datetime
        | ColumnType::Datetime4
        | ColumnType::Datetimen
        | ColumnType::Datetime2
        | ColumnType::DatetimeOffsetn => DataType::DateTime,
        ColumnType::Intn | ColumnType::SSVariant => DataType::Unknown,
    }
}

/// Active SQL Server row supporting zero-copy ordinal `ValueRef<'_>` and typed decoding.
#[derive(Debug)]
pub struct SqlServerRow {
    schema: Arc<ResultSchema>,
    col_kinds: Arc<[SqlServerColKind]>,
    row: TiberiusRow,
}

impl SqlServerRow {
    const fn new(
        schema: Arc<ResultSchema>,
        col_kinds: Arc<[SqlServerColKind]>,
        row: TiberiusRow,
    ) -> Self {
        Self {
            schema,
            col_kinds,
            row,
        }
    }

    fn replace_row(&mut self, row: TiberiusRow) {
        self.row = row;
    }

    #[inline]
    fn kind_at(&self, index: usize) -> Result<SqlServerColKind> {
        self.col_kinds
            .get(index)
            .copied()
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))
    }
}

impl Row for SqlServerRow {
    #[inline]
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    #[inline]
    fn len(&self) -> usize {
        self.schema.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let kind = self.kind_at(index)?;
        decode_cell(&self.row, kind, index)
    }

    #[inline]
    fn is_null(&self, index: usize) -> Result<bool> {
        if self.kind_at(index)? == SqlServerColKind::Null {
            return Ok(true);
        }
        let data = self
            .row
            .get_column_data(index)
            .map_err(Error::decode_from)?;
        Ok(column_data_is_null(data))
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        if self.kind_at(index)? == SqlServerColKind::Bool {
            return self.row.try_get(index).map_err(Error::decode_from);
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => bool::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        match self.kind_at(index)? {
            SqlServerColKind::I32 => self.row.try_get(index).map_err(Error::decode_from),
            SqlServerColKind::I16 => Ok(self
                .row
                .try_get::<i16, _>(index)
                .map_err(Error::decode_from)?
                .map(i32::from)),
            SqlServerColKind::U8 => Ok(self
                .row
                .try_get::<u8, _>(index)
                .map_err(Error::decode_from)?
                .map(i32::from)),
            _ => match self.get_ref(index)? {
                ValueRef::Null => Ok(None),
                value => i32::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        match self.kind_at(index)? {
            SqlServerColKind::I64 => self.row.try_get(index).map_err(Error::decode_from),
            SqlServerColKind::I32 => Ok(self
                .row
                .try_get::<i32, _>(index)
                .map_err(Error::decode_from)?
                .map(i64::from)),
            SqlServerColKind::I16 => Ok(self
                .row
                .try_get::<i16, _>(index)
                .map_err(Error::decode_from)?
                .map(i64::from)),
            SqlServerColKind::U8 => Ok(self
                .row
                .try_get::<u8, _>(index)
                .map_err(Error::decode_from)?
                .map(i64::from)),
            _ => match self.get_ref(index)? {
                ValueRef::Null => Ok(None),
                value => i64::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        if self.kind_at(index)? == SqlServerColKind::F32 {
            return self.row.try_get(index).map_err(Error::decode_from);
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => f32::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        match self.kind_at(index)? {
            SqlServerColKind::F64 => self.row.try_get(index).map_err(Error::decode_from),
            SqlServerColKind::F32 => Ok(self
                .row
                .try_get::<f32, _>(index)
                .map_err(Error::decode_from)?
                .map(f64::from)),
            _ => match self.get_ref(index)? {
                ValueRef::Null => Ok(None),
                value => f64::from_value_ref(value).map(Some),
            },
        }
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        if self.kind_at(index)? == SqlServerColKind::Str {
            return self.row.try_get(index).map_err(Error::decode_from);
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => <&str>::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        if self.kind_at(index)? == SqlServerColKind::Bytes {
            return self.row.try_get(index).map_err(Error::decode_from);
        }
        match self.get_ref(index)? {
            ValueRef::Null => Ok(None),
            value => <&[u8]>::from_value_ref(value).map(Some),
        }
    }
}

/// True streaming SQL Server query result polling `tiberius::QueryStream<'c>` row by row.
pub struct SqlServerQueryResult<'c> {
    schema: Arc<ResultSchema>,
    col_kinds: Arc<[SqlServerColKind]>,
    stream: QueryStream<'c>,
    current: Option<SqlServerRow>,
    done: bool,
    needs_cancel: Arc<AtomicBool>,
    poisoned: Arc<AtomicBool>,
}

impl Drop for SqlServerQueryResult<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.needs_cancel.store(true, Ordering::Release);
        }
    }
}

impl std::fmt::Debug for SqlServerQueryResult<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqlServerQueryResult")
            .field("schema", &self.schema)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl<'c> SqlServerQueryResult<'c> {
    pub(crate) const fn new(
        schema: Arc<ResultSchema>,
        col_kinds: Arc<[SqlServerColKind]>,
        stream: QueryStream<'c>,
        needs_cancel: Arc<AtomicBool>,
        poisoned: Arc<AtomicBool>,
    ) -> Self {
        Self {
            schema,
            col_kinds,
            stream,
            current: None,
            done: false,
            needs_cancel,
            poisoned,
        }
    }
}

impl QueryResult for SqlServerQueryResult<'_> {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(Ok(false));
        }

        loop {
            match std::task::ready!(Pin::new(&mut this.stream).poll_next(cx)) {
                None => {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Ok(false));
                }
                Some(Err(error)) => {
                    this.current = None;
                    this.done = true;
                    if crate::driver::is_connection_poisoning_error(&error) {
                        this.poisoned.store(true, Ordering::Release);
                    }
                    return Poll::Ready(Err(crate::driver::map_tiberius_error(&error)));
                }
                Some(Ok(QueryItem::Metadata(_))) => {}
                Some(Ok(QueryItem::Row(row))) => {
                    if row.result_index() != 0 {
                        continue;
                    }
                    if let Some(active) = &mut this.current {
                        active.replace_row(row);
                    } else {
                        this.current = Some(SqlServerRow::new(
                            Arc::clone(&this.schema),
                            Arc::clone(&this.col_kinds),
                            row,
                        ));
                    }
                    return Poll::Ready(Ok(true));
                }
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.current.as_ref().map(|row| row as &dyn Row)
    }
}

impl TypedQueryResult for SqlServerQueryResult<'_> {
    type Row<'r>
        = SqlServerRow
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&SqlServerRow> {
        self.current.as_ref()
    }
}

fn decode_cell(row: &TiberiusRow, kind: SqlServerColKind, index: usize) -> Result<ValueRef<'_>> {
    match kind {
        SqlServerColKind::Null => Ok(ValueRef::Null),
        SqlServerColKind::Bool => decode_typed::<bool>(row, index, ValueRef::Bool),
        SqlServerColKind::U8 => decode_typed::<u8>(row, index, ValueRef::U8),
        SqlServerColKind::I16 => decode_typed::<i16>(row, index, ValueRef::I16),
        SqlServerColKind::I32 => decode_typed::<i32>(row, index, ValueRef::I32),
        SqlServerColKind::I64 => decode_typed::<i64>(row, index, ValueRef::I64),
        SqlServerColKind::F32 => decode_typed::<f32>(row, index, ValueRef::F32),
        SqlServerColKind::F64 => decode_typed::<f64>(row, index, ValueRef::F64),
        SqlServerColKind::Decimal => {
            decode_typed::<rust_decimal::Decimal>(row, index, ValueRef::Decimal)
        }
        SqlServerColKind::Str => {
            let value: Option<&str> = row.try_get(index).map_err(Error::decode_from)?;
            Ok(value.map_or(ValueRef::Null, ValueRef::Str))
        }
        SqlServerColKind::Bytes => {
            let value: Option<&[u8]> = row.try_get(index).map_err(Error::decode_from)?;
            Ok(value.map_or(ValueRef::Null, ValueRef::Bytes))
        }
        SqlServerColKind::Uuid => {
            let value: Option<Uuid> = row.try_get(index).map_err(Error::decode_from)?;
            Ok(value.map_or(ValueRef::Null, ValueRef::Uuid))
        }
        SqlServerColKind::Date => {
            let value: Option<chrono::NaiveDate> =
                row.try_get(index).map_err(Error::decode_from)?;
            value.map_or(Ok(ValueRef::Null), naive_date_to_value_ref)
        }
        SqlServerColKind::Time => {
            let value: Option<chrono::NaiveTime> =
                row.try_get(index).map_err(Error::decode_from)?;
            value.map_or(Ok(ValueRef::Null), naive_time_to_value_ref)
        }
        SqlServerColKind::DateTime => {
            let value: Option<chrono::NaiveDateTime> =
                row.try_get(index).map_err(Error::decode_from)?;
            value.map_or(Ok(ValueRef::Null), naive_datetime_to_value_ref)
        }
        SqlServerColKind::DateTimeOffset => {
            let value: Option<chrono::DateTime<chrono::FixedOffset>> =
                row.try_get(index).map_err(Error::decode_from)?;
            value.map_or(Ok(ValueRef::Null), fixed_offset_to_timestamp_ref)
        }
        SqlServerColKind::Xml
        | SqlServerColKind::IntVar
        | SqlServerColKind::FloatVar
        | SqlServerColKind::Dynamic => decode_column_data(row, index),
    }
}

fn decode_typed<'a, T>(
    row: &'a TiberiusRow,
    index: usize,
    wrap: fn(T) -> ValueRef<'a>,
) -> Result<ValueRef<'a>>
where
    T: tiberius::FromSql<'a>,
{
    let value: Option<T> = row.try_get(index).map_err(Error::decode_from)?;
    Ok(value.map_or(ValueRef::Null, wrap))
}

const fn column_data_is_null(data: &ColumnData<'_>) -> bool {
    match data {
        ColumnData::U8(v) => v.is_none(),
        ColumnData::I16(v) => v.is_none(),
        ColumnData::I32(v) => v.is_none(),
        ColumnData::I64(v) => v.is_none(),
        ColumnData::F32(v) => v.is_none(),
        ColumnData::F64(v) => v.is_none(),
        ColumnData::Bit(v) => v.is_none(),
        ColumnData::String(v) => v.is_none(),
        ColumnData::Binary(v) => v.is_none(),
        ColumnData::Guid(v) => v.is_none(),
        ColumnData::Xml(v) => v.is_none(),
        ColumnData::Numeric(v) => v.is_none(),
        ColumnData::Date(v) => v.is_none(),
        ColumnData::Time(v) => v.is_none(),
        ColumnData::DateTime(v) => v.is_none(),
        ColumnData::SmallDateTime(v) => v.is_none(),
        ColumnData::DateTime2(v) => v.is_none(),
        ColumnData::DateTimeOffset(v) => v.is_none(),
    }
}

fn decode_column_data(row: &TiberiusRow, index: usize) -> Result<ValueRef<'_>> {
    let data = row.get_column_data(index).map_err(Error::decode_from)?;
    match data {
        ColumnData::U8(v) => Ok(v.map_or(ValueRef::Null, ValueRef::U8)),
        ColumnData::I16(v) => Ok(v.map_or(ValueRef::Null, ValueRef::I16)),
        ColumnData::I32(v) => Ok(v.map_or(ValueRef::Null, ValueRef::I32)),
        ColumnData::I64(v) => Ok(v.map_or(ValueRef::Null, ValueRef::I64)),
        ColumnData::F32(v) => Ok(v.map_or(ValueRef::Null, ValueRef::F32)),
        ColumnData::F64(v) => Ok(v.map_or(ValueRef::Null, ValueRef::F64)),
        ColumnData::Bit(v) => Ok(v.map_or(ValueRef::Null, ValueRef::Bool)),
        ColumnData::String(v) => Ok(v.as_deref().map_or(ValueRef::Null, ValueRef::Str)),
        ColumnData::Binary(v) => Ok(v.as_deref().map_or(ValueRef::Null, ValueRef::Bytes)),
        ColumnData::Guid(v) => Ok(v.map_or(ValueRef::Null, ValueRef::Uuid)),
        ColumnData::Xml(v) => Ok(v
            .as_deref()
            .map_or(ValueRef::Null, |xml| ValueRef::Str(xml.as_ref()))),
        ColumnData::Numeric(_) => {
            decode_typed::<rust_decimal::Decimal>(row, index, ValueRef::Decimal)
        }
        ColumnData::Date(_) => {
            let value: Option<chrono::NaiveDate> =
                row.try_get(index).map_err(Error::decode_from)?;
            value.map_or(Ok(ValueRef::Null), naive_date_to_value_ref)
        }
        ColumnData::Time(_) => {
            let value: Option<chrono::NaiveTime> =
                row.try_get(index).map_err(Error::decode_from)?;
            value.map_or(Ok(ValueRef::Null), naive_time_to_value_ref)
        }
        ColumnData::DateTime(_) | ColumnData::SmallDateTime(_) | ColumnData::DateTime2(_) => {
            let value: Option<chrono::NaiveDateTime> =
                row.try_get(index).map_err(Error::decode_from)?;
            value.map_or(Ok(ValueRef::Null), naive_datetime_to_value_ref)
        }
        ColumnData::DateTimeOffset(_) => {
            let value: Option<chrono::DateTime<chrono::FixedOffset>> =
                row.try_get(index).map_err(Error::decode_from)?;
            value.map_or(Ok(ValueRef::Null), fixed_offset_to_timestamp_ref)
        }
    }
}

fn naive_date_to_value_ref<'a>(value: chrono::NaiveDate) -> Result<ValueRef<'a>> {
    let year = i16::try_from(value.year()).map_err(|error| Error::decode(error.to_string()))?;
    let month = i8::try_from(value.month()).map_err(|error| Error::decode(error.to_string()))?;
    let day = i8::try_from(value.day()).map_err(|error| Error::decode(error.to_string()))?;
    let date = jiff::civil::Date::new(year, month, day)
        .map_err(|error| Error::decode(error.to_string()))?;
    Ok(ValueRef::Date(date))
}

fn naive_time_to_value_ref<'a>(value: chrono::NaiveTime) -> Result<ValueRef<'a>> {
    let hour = i8::try_from(value.hour()).map_err(|error| Error::decode(error.to_string()))?;
    let minute = i8::try_from(value.minute()).map_err(|error| Error::decode(error.to_string()))?;
    let second = i8::try_from(value.second()).map_err(|error| Error::decode(error.to_string()))?;
    let nanosecond =
        i32::try_from(value.nanosecond()).map_err(|error| Error::decode(error.to_string()))?;
    let time = jiff::civil::Time::new(hour, minute, second, nanosecond)
        .map_err(|error| Error::decode(error.to_string()))?;
    Ok(ValueRef::Time(time))
}

fn naive_datetime_to_value_ref<'a>(value: chrono::NaiveDateTime) -> Result<ValueRef<'a>> {
    let year = i16::try_from(value.year()).map_err(|error| Error::decode(error.to_string()))?;
    let month = i8::try_from(value.month()).map_err(|error| Error::decode(error.to_string()))?;
    let day = i8::try_from(value.day()).map_err(|error| Error::decode(error.to_string()))?;
    let hour = i8::try_from(value.hour()).map_err(|error| Error::decode(error.to_string()))?;
    let minute = i8::try_from(value.minute()).map_err(|error| Error::decode(error.to_string()))?;
    let second = i8::try_from(value.second()).map_err(|error| Error::decode(error.to_string()))?;
    let nanosecond =
        i32::try_from(value.nanosecond()).map_err(|error| Error::decode(error.to_string()))?;
    let datetime = jiff::civil::DateTime::new(year, month, day, hour, minute, second, nanosecond)
        .map_err(|error| Error::decode(error.to_string()))?;
    Ok(ValueRef::DateTime(datetime))
}

fn fixed_offset_to_timestamp_ref<'a>(
    value: chrono::DateTime<chrono::FixedOffset>,
) -> Result<ValueRef<'a>> {
    let secs = value.timestamp();
    let nanos = i32::try_from(value.timestamp_subsec_nanos())
        .map_err(|error| Error::decode(error.to_string()))?;
    let ts = jiff::Timestamp::new(secs, nanos).map_err(|error| Error::decode(error.to_string()))?;
    Ok(ValueRef::Timestamp(ts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::RowExt;
    use std::borrow::Cow;

    #[test]
    fn test_zero_copy_ordinal_decoding() -> Result<()> {
        let uuid = Uuid::from_u128(0x67e5_501c_a4aa_4262_8fb4_62e2_5b24_7b4f);
        let tiberius_row = TiberiusRow::builder()
            .column("id", ColumnType::Int4, ColumnData::I32(Some(42)))
            .column(
                "name",
                ColumnType::NVarchar,
                ColumnData::String(Some(Cow::Borrowed("Alice"))),
            )
            .column(
                "blob",
                ColumnType::BigVarBin,
                ColumnData::Binary(Some(Cow::Borrowed(&[1u8, 2, 3]))),
            )
            .column("flag", ColumnType::Bit, ColumnData::Bit(Some(true)))
            .column("small", ColumnType::Intn, ColumnData::I16(Some(7)))
            .column("money", ColumnType::Money, ColumnData::F64(Some(99.5)))
            .column("uid", ColumnType::Guid, ColumnData::Guid(Some(uuid)))
            .column("missing", ColumnType::Int8, ColumnData::I64(None))
            .build();

        let schema = ResultSchema::from_names([
            "id", "name", "blob", "flag", "small", "money", "uid", "missing",
        ]);
        let col_kinds: Arc<[SqlServerColKind]> = Arc::from(
            tiberius_row
                .columns()
                .iter()
                .map(|c| SqlServerColKind::from_column_type(c.column_type()))
                .collect::<Vec<_>>(),
        );
        let row = SqlServerRow::new(schema, col_kinds, tiberius_row);

        assert_eq!(row.get::<i32>(0)?, 42);
        assert_eq!(row.get::<&str>(1)?, "Alice");
        assert_eq!(row.get::<&[u8]>(2)?, &[1u8, 2, 3]);
        assert!(row.get::<bool>(3)?);
        assert_eq!(row.get::<i16>(4)?, 7);
        assert!((row.get::<f64>(5)? - 99.5).abs() < f64::EPSILON);
        assert_eq!(row.get::<Uuid>(6)?, uuid);
        assert_eq!(row.get::<Option<i64>>(7)?, None);
        assert!(!row.is_null(0)?);
        assert!(row.is_null(7)?);
        assert!(row.is_null(99).is_err());
        assert!(row.get_ref(99).is_err());
        Ok(())
    }

    #[test]
    fn test_typed_accessors_widening_and_replace_row() -> Result<()> {
        let row1 = TiberiusRow::builder()
            .column("u8", ColumnType::Int1, ColumnData::U8(Some(7)))
            .column("i16", ColumnType::Int2, ColumnData::I16(Some(-12)))
            .column("i32", ColumnType::Int4, ColumnData::I32(Some(100)))
            .column("i64", ColumnType::Int8, ColumnData::I64(Some(1000)))
            .column("f32", ColumnType::Float4, ColumnData::F32(Some(1.5)))
            .column("f64", ColumnType::Float8, ColumnData::F64(Some(2.5)))
            .column("b", ColumnType::Bit, ColumnData::Bit(Some(true)))
            .column(
                "s",
                ColumnType::NVarchar,
                ColumnData::String(Some(Cow::Borrowed("hi"))),
            )
            .column(
                "bin",
                ColumnType::BigVarBin,
                ColumnData::Binary(Some(Cow::Borrowed(&[4u8, 5]))),
            )
            .column("n", ColumnType::Null, ColumnData::I32(None))
            .build();
        let schema = ResultSchema::from_names([
            "u8", "i16", "i32", "i64", "f32", "f64", "b", "s", "bin", "n",
        ]);
        let col_kinds: Arc<[SqlServerColKind]> = Arc::from(
            row1.columns()
                .iter()
                .map(|c| SqlServerColKind::from_column_type(c.column_type()))
                .collect::<Vec<_>>(),
        );
        let mut view = SqlServerRow::new(schema, col_kinds, row1);

        assert_eq!(view.get_i32(0)?, Some(7));
        assert_eq!(view.get_i32(1)?, Some(-12));
        assert_eq!(view.get_i32(2)?, Some(100));
        assert_eq!(view.get_i64(0)?, Some(7));
        assert_eq!(view.get_i64(1)?, Some(-12));
        assert_eq!(view.get_i64(2)?, Some(100));
        assert_eq!(view.get_i64(3)?, Some(1000));
        assert!(matches!(view.get_f32(4)?, Some(v) if (v - 1.5).abs() < f32::EPSILON));
        assert!(matches!(view.get_f64(4)?, Some(v) if (v - 1.5).abs() < f64::EPSILON));
        assert!(matches!(view.get_f64(5)?, Some(v) if (v - 2.5).abs() < f64::EPSILON));
        assert_eq!(view.get_bool(6)?, Some(true));
        assert_eq!(view.get_str(7)?, Some("hi"));
        assert_eq!(view.get_bytes(8)?, Some([4u8, 5].as_slice()));
        assert!(view.is_null(9)?);

        let row2 = TiberiusRow::builder()
            .column("u8", ColumnType::Int1, ColumnData::U8(None))
            .column("i16", ColumnType::Int2, ColumnData::I16(None))
            .column("i32", ColumnType::Int4, ColumnData::I32(Some(200)))
            .column("i64", ColumnType::Int8, ColumnData::I64(None))
            .column("f32", ColumnType::Float4, ColumnData::F32(None))
            .column("f64", ColumnType::Float8, ColumnData::F64(None))
            .column("b", ColumnType::Bit, ColumnData::Bit(None))
            .column("s", ColumnType::NVarchar, ColumnData::String(None))
            .column("bin", ColumnType::BigVarBin, ColumnData::Binary(None))
            .column("n", ColumnType::Null, ColumnData::I32(None))
            .build();
        view.replace_row(row2);
        assert!(view.is_null(0)?);
        assert_eq!(view.get_i32(2)?, Some(200));
        assert_eq!(view.get_str(7)?, None);
        assert_eq!(view.get_bytes(8)?, None);
        Ok(())
    }

    #[test]
    fn test_column_type_classification_all_variants() {
        let cases = [
            (ColumnType::Null, SqlServerColKind::Null, DataType::Null),
            (ColumnType::Bit, SqlServerColKind::Bool, DataType::Bool),
            (ColumnType::Bitn, SqlServerColKind::Bool, DataType::Bool),
            (ColumnType::Int1, SqlServerColKind::U8, DataType::U8),
            (ColumnType::Int2, SqlServerColKind::I16, DataType::I16),
            (ColumnType::Int4, SqlServerColKind::I32, DataType::I32),
            (ColumnType::Int8, SqlServerColKind::I64, DataType::I64),
            (
                ColumnType::Intn,
                SqlServerColKind::IntVar,
                DataType::Unknown,
            ),
            (ColumnType::Float4, SqlServerColKind::F32, DataType::F32),
            (ColumnType::Float8, SqlServerColKind::F64, DataType::F64),
            (
                ColumnType::Floatn,
                SqlServerColKind::FloatVar,
                DataType::F64,
            ),
            (ColumnType::Money, SqlServerColKind::FloatVar, DataType::F64),
            (
                ColumnType::Money4,
                SqlServerColKind::FloatVar,
                DataType::F64,
            ),
            (
                ColumnType::Decimaln,
                SqlServerColKind::Decimal,
                DataType::Decimal,
            ),
            (
                ColumnType::Numericn,
                SqlServerColKind::Decimal,
                DataType::Decimal,
            ),
            (ColumnType::BigVarChar, SqlServerColKind::Str, DataType::Str),
            (ColumnType::BigChar, SqlServerColKind::Str, DataType::Str),
            (ColumnType::NVarchar, SqlServerColKind::Str, DataType::Str),
            (ColumnType::NChar, SqlServerColKind::Str, DataType::Str),
            (ColumnType::Text, SqlServerColKind::Str, DataType::Str),
            (ColumnType::NText, SqlServerColKind::Str, DataType::Str),
            (ColumnType::Xml, SqlServerColKind::Xml, DataType::Str),
            (
                ColumnType::BigVarBin,
                SqlServerColKind::Bytes,
                DataType::Bytes,
            ),
            (
                ColumnType::BigBinary,
                SqlServerColKind::Bytes,
                DataType::Bytes,
            ),
            (ColumnType::Image, SqlServerColKind::Bytes, DataType::Bytes),
            (ColumnType::Udt, SqlServerColKind::Bytes, DataType::Bytes),
            (ColumnType::Guid, SqlServerColKind::Uuid, DataType::Uuid),
            (ColumnType::Daten, SqlServerColKind::Date, DataType::Date),
            (ColumnType::Timen, SqlServerColKind::Time, DataType::Time),
            (
                ColumnType::Datetime,
                SqlServerColKind::DateTime,
                DataType::DateTime,
            ),
            (
                ColumnType::Datetime4,
                SqlServerColKind::DateTime,
                DataType::DateTime,
            ),
            (
                ColumnType::Datetimen,
                SqlServerColKind::DateTime,
                DataType::DateTime,
            ),
            (
                ColumnType::Datetime2,
                SqlServerColKind::DateTime,
                DataType::DateTime,
            ),
            (
                ColumnType::DatetimeOffsetn,
                SqlServerColKind::DateTimeOffset,
                DataType::DateTime,
            ),
            (
                ColumnType::SSVariant,
                SqlServerColKind::Dynamic,
                DataType::Unknown,
            ),
        ];

        for (col_type, expected_kind, expected_dt) in cases {
            assert_eq!(SqlServerColKind::from_column_type(col_type), expected_kind);
            assert_eq!(tiberius_to_data_type(col_type), expected_dt);
        }
    }

    #[test]
    fn test_decode_cell_all_typed_kinds_and_nulls() -> Result<()> {
        let uuid = Uuid::from_u128(0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10);
        let tds_date = tiberius::time::Date::new(738_885);
        let tds_time = tiberius::time::Time::new(36_610_000, 3);
        let tds_dt2 = tiberius::time::DateTime2::new(tds_date, tds_time);
        let tds_offset = tiberius::time::DateTimeOffset::new(tds_dt2, 60);
        let numeric = tiberius::numeric::Numeric::new_with_scale(12_345, 2);

        let tiberius_row = TiberiusRow::builder()
            .column("c_null", ColumnType::Null, ColumnData::I32(None))
            .column("c_u8", ColumnType::Int1, ColumnData::U8(Some(9)))
            .column("c_i16", ColumnType::Int2, ColumnData::I16(Some(-16)))
            .column("c_i64", ColumnType::Int8, ColumnData::I64(Some(999)))
            .column("c_f32", ColumnType::Float4, ColumnData::F32(Some(1.5)))
            .column("c_f64", ColumnType::Float8, ColumnData::F64(Some(2.5)))
            .column(
                "c_dec",
                ColumnType::Decimaln,
                ColumnData::Numeric(Some(numeric)),
            )
            .column(
                "c_date",
                ColumnType::Daten,
                ColumnData::Date(Some(tds_date)),
            )
            .column(
                "c_time",
                ColumnType::Timen,
                ColumnData::Time(Some(tds_time)),
            )
            .column(
                "c_dt2",
                ColumnType::Datetime2,
                ColumnData::DateTime2(Some(tds_dt2)),
            )
            .column(
                "c_dto",
                ColumnType::DatetimeOffsetn,
                ColumnData::DateTimeOffset(Some(tds_offset)),
            )
            .column("c_date_null", ColumnType::Daten, ColumnData::Date(None))
            .column("c_time_null", ColumnType::Timen, ColumnData::Time(None))
            .column(
                "c_dt_null",
                ColumnType::Datetime2,
                ColumnData::DateTime2(None),
            )
            .column(
                "c_dto_null",
                ColumnType::DatetimeOffsetn,
                ColumnData::DateTimeOffset(None),
            )
            .column("c_str_null", ColumnType::NVarchar, ColumnData::String(None))
            .column(
                "c_bin_null",
                ColumnType::BigVarBin,
                ColumnData::Binary(None),
            )
            .column("c_uid_null", ColumnType::Guid, ColumnData::Guid(None))
            .column("c_uid", ColumnType::Guid, ColumnData::Guid(Some(uuid)))
            .build();

        let col_names: Vec<&str> = tiberius_row
            .columns()
            .iter()
            .map(tiberius::Column::name)
            .collect();
        let schema = ResultSchema::from_names(col_names);
        let col_kinds: Arc<[SqlServerColKind]> = Arc::from(
            tiberius_row
                .columns()
                .iter()
                .map(|c| SqlServerColKind::from_column_type(c.column_type()))
                .collect::<Vec<_>>(),
        );
        let row = SqlServerRow::new(schema, col_kinds, tiberius_row);

        assert_eq!(row.schema().len(), 19);
        assert_eq!(row.len(), 19);
        assert_eq!(row.get_ref(0)?, ValueRef::Null);
        assert_eq!(row.get_ref(1)?, ValueRef::U8(9));
        assert_eq!(row.get_ref(2)?, ValueRef::I16(-16));
        assert_eq!(row.get_ref(3)?, ValueRef::I64(999));
        assert!(matches!(row.get_ref(4)?, ValueRef::F32(v) if (v - 1.5).abs() < f32::EPSILON));
        assert!(matches!(row.get_ref(5)?, ValueRef::F64(v) if (v - 2.5).abs() < f64::EPSILON));
        assert_eq!(
            row.get_ref(6)?,
            ValueRef::Decimal(rust_decimal::Decimal::new(12_345, 2))
        );
        assert!(matches!(row.get_ref(7)?, ValueRef::Date(_)));
        assert!(matches!(row.get_ref(8)?, ValueRef::Time(_)));
        assert!(matches!(row.get_ref(9)?, ValueRef::DateTime(_)));
        assert!(matches!(row.get_ref(10)?, ValueRef::Timestamp(_)));
        for null_idx in 11..=17 {
            assert_eq!(row.get_ref(null_idx)?, ValueRef::Null);
        }
        assert_eq!(row.get_ref(18)?, ValueRef::Uuid(uuid));
        Ok(())
    }

    #[test]
    fn test_decode_column_data_scalars_and_xml() -> Result<()> {
        let uuid = Uuid::from_u128(0xaaaa_bbbb_cccc_dddd_eeee_ffff_0000_1111);
        let numeric = tiberius::numeric::Numeric::new_with_scale(500, 2);
        let xml = tiberius::xml::XmlData::new("<root/>");

        let tiberius_row = TiberiusRow::builder()
            .column("d_u8", ColumnType::SSVariant, ColumnData::U8(Some(5)))
            .column("d_i16", ColumnType::SSVariant, ColumnData::I16(Some(-6)))
            .column("d_i32", ColumnType::SSVariant, ColumnData::I32(Some(7)))
            .column("d_i64", ColumnType::SSVariant, ColumnData::I64(Some(8)))
            .column("d_f32", ColumnType::SSVariant, ColumnData::F32(Some(1.25)))
            .column("d_f64", ColumnType::SSVariant, ColumnData::F64(Some(2.25)))
            .column("d_bit", ColumnType::SSVariant, ColumnData::Bit(Some(false)))
            .column(
                "d_str",
                ColumnType::SSVariant,
                ColumnData::String(Some(Cow::Borrowed("dyn"))),
            )
            .column(
                "d_bin",
                ColumnType::SSVariant,
                ColumnData::Binary(Some(Cow::Borrowed(&[9u8, 8]))),
            )
            .column(
                "d_guid",
                ColumnType::SSVariant,
                ColumnData::Guid(Some(uuid)),
            )
            .column(
                "d_xml",
                ColumnType::Xml,
                ColumnData::Xml(Some(Cow::Owned(xml))),
            )
            .column("d_xml_null", ColumnType::Xml, ColumnData::Xml(None))
            .column(
                "d_num",
                ColumnType::SSVariant,
                ColumnData::Numeric(Some(numeric)),
            )
            .build();

        assert_eq!(decode_column_data(&tiberius_row, 0)?, ValueRef::U8(5));
        assert_eq!(decode_column_data(&tiberius_row, 1)?, ValueRef::I16(-6));
        assert_eq!(decode_column_data(&tiberius_row, 2)?, ValueRef::I32(7));
        assert_eq!(decode_column_data(&tiberius_row, 3)?, ValueRef::I64(8));
        assert!(matches!(
            decode_column_data(&tiberius_row, 4)?,
            ValueRef::F32(v) if (v - 1.25).abs() < f32::EPSILON
        ));
        assert!(matches!(
            decode_column_data(&tiberius_row, 5)?,
            ValueRef::F64(v) if (v - 2.25).abs() < f64::EPSILON
        ));
        assert_eq!(decode_column_data(&tiberius_row, 6)?, ValueRef::Bool(false));
        assert_eq!(decode_column_data(&tiberius_row, 7)?, ValueRef::Str("dyn"));
        assert_eq!(
            decode_column_data(&tiberius_row, 8)?,
            ValueRef::Bytes(&[9u8, 8])
        );
        assert_eq!(decode_column_data(&tiberius_row, 9)?, ValueRef::Uuid(uuid));
        assert_eq!(
            decode_column_data(&tiberius_row, 10)?,
            ValueRef::Str("<root/>")
        );
        assert_eq!(decode_column_data(&tiberius_row, 11)?, ValueRef::Null);
        assert_eq!(
            decode_column_data(&tiberius_row, 12)?,
            ValueRef::Decimal(rust_decimal::Decimal::new(500, 2))
        );
        assert!(decode_column_data(&tiberius_row, 99).is_err());
        Ok(())
    }

    #[test]
    fn test_decode_column_data_temporals() -> Result<()> {
        let tds_date = tiberius::time::Date::new(738_885);
        let tds_time = tiberius::time::Time::new(36_610_000, 3);
        let tds_dt = tiberius::time::DateTime::new(45_000, 300);
        let tds_small_dt = tiberius::time::SmallDateTime::new(45_000, 60);
        let tds_dt2 = tiberius::time::DateTime2::new(tds_date, tds_time);
        let tds_offset = tiberius::time::DateTimeOffset::new(tds_dt2, -30);

        let tiberius_row = TiberiusRow::builder()
            .column(
                "d_date",
                ColumnType::SSVariant,
                ColumnData::Date(Some(tds_date)),
            )
            .column(
                "d_time",
                ColumnType::SSVariant,
                ColumnData::Time(Some(tds_time)),
            )
            .column(
                "d_dt",
                ColumnType::SSVariant,
                ColumnData::DateTime(Some(tds_dt)),
            )
            .column(
                "d_sdt",
                ColumnType::SSVariant,
                ColumnData::SmallDateTime(Some(tds_small_dt)),
            )
            .column(
                "d_dt2",
                ColumnType::SSVariant,
                ColumnData::DateTime2(Some(tds_dt2)),
            )
            .column(
                "d_dto",
                ColumnType::SSVariant,
                ColumnData::DateTimeOffset(Some(tds_offset)),
            )
            .column("d_date_null", ColumnType::SSVariant, ColumnData::Date(None))
            .column("d_time_null", ColumnType::SSVariant, ColumnData::Time(None))
            .column(
                "d_dt_null",
                ColumnType::SSVariant,
                ColumnData::DateTime(None),
            )
            .column(
                "d_dto_null",
                ColumnType::SSVariant,
                ColumnData::DateTimeOffset(None),
            )
            .build();

        assert!(matches!(
            decode_column_data(&tiberius_row, 0)?,
            ValueRef::Date(_)
        ));
        assert!(matches!(
            decode_column_data(&tiberius_row, 1)?,
            ValueRef::Time(_)
        ));
        assert!(matches!(
            decode_column_data(&tiberius_row, 2)?,
            ValueRef::DateTime(_)
        ));
        assert!(matches!(
            decode_column_data(&tiberius_row, 3)?,
            ValueRef::DateTime(_)
        ));
        assert!(matches!(
            decode_column_data(&tiberius_row, 4)?,
            ValueRef::DateTime(_)
        ));
        assert!(matches!(
            decode_column_data(&tiberius_row, 5)?,
            ValueRef::Timestamp(_)
        ));
        for null_idx in 6..=9 {
            assert_eq!(decode_column_data(&tiberius_row, null_idx)?, ValueRef::Null);
        }
        Ok(())
    }

    #[test]
    fn test_naive_temporal_helpers() -> Result<()> {
        if let Some(d) = chrono::NaiveDate::from_ymd_opt(2025, 2, 10) {
            assert_eq!(
                naive_date_to_value_ref(d)?,
                ValueRef::Date(jiff::civil::date(2025, 2, 10))
            );
        }
        if let Some(t) = chrono::NaiveTime::from_hms_nano_opt(8, 15, 30, 500) {
            assert_eq!(
                naive_time_to_value_ref(t)?,
                ValueRef::Time(jiff::civil::time(8, 15, 30, 500))
            );
        }
        if let (Some(d), Some(t)) = (
            chrono::NaiveDate::from_ymd_opt(2025, 2, 10),
            chrono::NaiveTime::from_hms_nano_opt(8, 15, 30, 500),
        ) {
            assert_eq!(
                naive_datetime_to_value_ref(chrono::NaiveDateTime::new(d, t))?,
                ValueRef::DateTime(jiff::civil::datetime(2025, 2, 10, 8, 15, 30, 500))
            );
        }
        if let Some(d) = chrono::NaiveDate::from_ymd_opt(40_000, 1, 1) {
            assert!(naive_date_to_value_ref(d).is_err());
        }
        // Out-of-range jiff years that fit in i16 and leap-second nanoseconds must return Decode errors without panicking.
        for bad_year in [10_000, -10_000] {
            let d = chrono::NaiveDate::from_ymd_opt(bad_year, 1, 1).expect("valid chrono year");
            assert!(matches!(
                naive_date_to_value_ref(d).map_err(Error::into_kind),
                Err(rsql_driver::ErrorKind::Decode(_))
            ));
            let t = chrono::NaiveTime::from_hms_opt(0, 0, 0).expect("midnight");
            assert!(matches!(
                naive_datetime_to_value_ref(chrono::NaiveDateTime::new(d, t))
                    .map_err(Error::into_kind),
                Err(rsql_driver::ErrorKind::Decode(_))
            ));
        }
        let leap_time =
            chrono::NaiveTime::from_hms_nano_opt(23, 59, 59, 1_000_000_000).expect("leap second");
        assert!(matches!(
            naive_time_to_value_ref(leap_time).map_err(Error::into_kind),
            Err(rsql_driver::ErrorKind::Decode(_))
        ));
        let valid_date = chrono::NaiveDate::from_ymd_opt(2025, 2, 10).expect("valid date");
        assert!(matches!(
            naive_datetime_to_value_ref(chrono::NaiveDateTime::new(valid_date, leap_time))
                .map_err(Error::into_kind),
            Err(rsql_driver::ErrorKind::Decode(_))
        ));
        Ok(())
    }

    #[test]
    fn test_decode_cell_type_mismatch_errors() {
        let row = TiberiusRow::builder()
            .column(
                "bad_i32",
                ColumnType::Int4,
                ColumnData::String(Some(Cow::Borrowed("x"))),
            )
            .column("bad_str", ColumnType::NVarchar, ColumnData::I32(Some(1)))
            .column("bad_bin", ColumnType::BigVarBin, ColumnData::I32(Some(1)))
            .column("bad_uid", ColumnType::Guid, ColumnData::I32(Some(1)))
            .column("bad_date", ColumnType::Daten, ColumnData::I32(Some(1)))
            .column("bad_time", ColumnType::Timen, ColumnData::I32(Some(1)))
            .column("bad_dt", ColumnType::Datetime2, ColumnData::I32(Some(1)))
            .column(
                "bad_dto",
                ColumnType::DatetimeOffsetn,
                ColumnData::I32(Some(1)),
            )
            .build();

        assert!(decode_cell(&row, SqlServerColKind::I32, 0).is_err());
        assert!(decode_cell(&row, SqlServerColKind::Str, 1).is_err());
        assert!(decode_cell(&row, SqlServerColKind::Bytes, 2).is_err());
        assert!(decode_cell(&row, SqlServerColKind::Uuid, 3).is_err());
        assert!(decode_cell(&row, SqlServerColKind::Date, 4).is_err());
        assert!(decode_cell(&row, SqlServerColKind::Time, 5).is_err());
        assert!(decode_cell(&row, SqlServerColKind::DateTime, 6).is_err());
        assert!(decode_cell(&row, SqlServerColKind::DateTimeOffset, 7).is_err());
    }

    #[test]
    fn test_column_data_is_null_all_variants() {
        let variants = [
            ColumnData::U8(None),
            ColumnData::I16(None),
            ColumnData::I32(None),
            ColumnData::I64(None),
            ColumnData::F32(None),
            ColumnData::F64(None),
            ColumnData::Bit(None),
            ColumnData::String(None),
            ColumnData::Binary(None),
            ColumnData::Guid(None),
            ColumnData::Xml(None),
            ColumnData::Numeric(None),
            ColumnData::Date(None),
            ColumnData::Time(None),
            ColumnData::DateTime(None),
            ColumnData::SmallDateTime(None),
            ColumnData::DateTime2(None),
            ColumnData::DateTimeOffset(None),
        ];
        for v in &variants {
            assert!(column_data_is_null(v));
        }
    }

    #[test]
    fn test_sqlserver_row_typed_getter_fallbacks_and_nulls() -> Result<()> {
        let tiberius_row = TiberiusRow::builder()
            .column("b", ColumnType::SSVariant, ColumnData::Bit(Some(true)))
            .column("i32", ColumnType::Intn, ColumnData::I32(Some(12)))
            .column("i64", ColumnType::Intn, ColumnData::I64(Some(34)))
            .column("f32", ColumnType::Floatn, ColumnData::F32(Some(1.5)))
            .column("f64", ColumnType::Floatn, ColumnData::F64(Some(2.5)))
            .column(
                "s",
                ColumnType::SSVariant,
                ColumnData::String(Some(Cow::Borrowed("ok"))),
            )
            .column(
                "bin",
                ColumnType::SSVariant,
                ColumnData::Binary(Some(Cow::Borrowed(b"xy"))),
            )
            .column("n", ColumnType::SSVariant, ColumnData::I32(None))
            .build();
        let schema = ResultSchema::from_names(["b", "i32", "i64", "f32", "f64", "s", "bin", "n"]);
        let col_kinds: Arc<[SqlServerColKind]> = Arc::from(
            tiberius_row
                .columns()
                .iter()
                .map(|c| SqlServerColKind::from_column_type(c.column_type()))
                .collect::<Vec<_>>(),
        );
        let row = SqlServerRow::new(schema, col_kinds, tiberius_row);

        assert_eq!(row.get_bool(0)?, Some(true));
        assert_eq!(row.get_i32(1)?, Some(12));
        assert_eq!(row.get_i64(2)?, Some(34));
        assert_eq!(row.get_f32(3)?.map(f32::to_bits), Some(1.5f32.to_bits()));
        assert_eq!(row.get_f64(4)?.map(f64::to_bits), Some(2.5f64.to_bits()));
        assert_eq!(row.get_str(5)?, Some("ok"));
        assert_eq!(row.get_bytes(6)?, Some(b"xy".as_slice()));

        assert_eq!(row.get_bool(7)?, None);
        assert_eq!(row.get_i32(7)?, None);
        assert_eq!(row.get_i64(7)?, None);
        assert_eq!(row.get_f32(7)?, None);
        assert_eq!(row.get_f64(7)?, None);
        assert_eq!(row.get_str(7)?, None);
        assert_eq!(row.get_bytes(7)?, None);
        Ok(())
    }

    #[test]
    fn test_sqlserver_row_typed_getter_decode_errors() {
        let bad = TiberiusRow::builder()
            .column("b", ColumnType::Bit, ColumnData::I32(Some(1)))
            .column(
                "i32",
                ColumnType::Int4,
                ColumnData::String(Some(Cow::Borrowed("x"))),
            )
            .column(
                "i16",
                ColumnType::Int2,
                ColumnData::String(Some(Cow::Borrowed("x"))),
            )
            .column(
                "u8",
                ColumnType::Int1,
                ColumnData::String(Some(Cow::Borrowed("x"))),
            )
            .column(
                "i64",
                ColumnType::Int8,
                ColumnData::String(Some(Cow::Borrowed("x"))),
            )
            .column(
                "f32",
                ColumnType::Float4,
                ColumnData::String(Some(Cow::Borrowed("x"))),
            )
            .column(
                "f64",
                ColumnType::Float8,
                ColumnData::String(Some(Cow::Borrowed("x"))),
            )
            .column("s", ColumnType::NVarchar, ColumnData::I32(Some(1)))
            .column("bin", ColumnType::BigVarBin, ColumnData::I32(Some(1)))
            .build();
        let schema =
            ResultSchema::from_names(["b", "i32", "i16", "u8", "i64", "f32", "f64", "s", "bin"]);
        let col_kinds: Arc<[SqlServerColKind]> = Arc::from(
            bad.columns()
                .iter()
                .map(|c| SqlServerColKind::from_column_type(c.column_type()))
                .collect::<Vec<_>>(),
        );
        let row = SqlServerRow::new(schema, col_kinds, bad);
        assert!(row.get_bool(0).is_err());
        assert!(row.get_i32(1).is_err());
        assert!(row.get_i32(2).is_err());
        assert!(row.get_i32(3).is_err());
        assert!(row.get_i64(4).is_err());
        assert!(row.get_i64(1).is_err());
        assert!(row.get_i64(2).is_err());
        assert!(row.get_i64(3).is_err());
        assert!(row.get_f32(5).is_err());
        assert!(row.get_f64(6).is_err());
        assert!(row.get_f64(5).is_err());
        assert!(row.get_str(7).is_err());
        assert!(row.get_bytes(8).is_err());
    }
}
