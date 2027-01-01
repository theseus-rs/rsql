use crate::Results;
use crate::Results::Query;
use crate::error::Result;
use crate::footer::write_footer;
use crate::formatter::FormatterOptions;
use crate::truncate::truncate_str;
use crate::writers::Output;
use csv::QuoteStyle;
use rsql_drivers::{
    BoolColumn, ColumnData, Error as DriverError, QueryResultExt, StrColumn, ValueRef, format_date,
    format_datetime, format_decimal, format_time,
};
use std::io::Write;

const CSV_BUFFER_CAPACITY: usize = 64 * 1024;

pub async fn format(
    options: &FormatterOptions,
    delimiter: u8,
    quote_style: QuoteStyle,
    results: &mut Results<'_>,
    output: &mut Output,
) -> Result<()> {
    let rows = format_delimited(options, delimiter, quote_style, results, output).await?;
    write_footer(options, results, rows, output)
}

#[inline]
fn write_field_truncated<W: Write>(
    writer: &mut csv::Writer<W>,
    text: &str,
    max_cell_bytes: usize,
) -> Result<()> {
    if max_cell_bytes == 0 || text.len() <= max_cell_bytes {
        writer.write_field(text)?;
    } else {
        let cell = truncate_str(text, max_cell_bytes);
        writer.write_field(cell.as_ref())?;
    }
    Ok(())
}

#[inline]
fn write_int_field<W: Write, T: itoa::Integer>(
    writer: &mut csv::Writer<W>,
    value: T,
    max_cell_bytes: usize,
) -> Result<()> {
    let mut ibuf = itoa::Buffer::new();
    write_field_truncated(writer, ibuf.format(value), max_cell_bytes)
}

#[inline]
fn write_f32_field<W: Write>(
    writer: &mut csv::Writer<W>,
    value: f32,
    max_cell_bytes: usize,
    scratch: &mut String,
) -> Result<()> {
    if value.is_finite() {
        let mut rbuf = ryu::Buffer::new();
        let formatted = rbuf.format_finite(value);
        if !formatted.contains(['e', 'E']) {
            let text = formatted.strip_suffix(".0").unwrap_or(formatted);
            return write_field_truncated(writer, text, max_cell_bytes);
        }
    }
    scratch.clear();
    ValueRef::F32(value)
        .write_display(scratch)
        .unwrap_or_default();
    write_field_truncated(writer, scratch, max_cell_bytes)
}

#[inline]
fn write_f64_field<W: Write>(
    writer: &mut csv::Writer<W>,
    value: f64,
    max_cell_bytes: usize,
    scratch: &mut String,
) -> Result<()> {
    if value.is_finite() {
        let mut rbuf = ryu::Buffer::new();
        let formatted = rbuf.format_finite(value);
        if !formatted.contains(['e', 'E']) {
            let text = formatted.strip_suffix(".0").unwrap_or(formatted);
            return write_field_truncated(writer, text, max_cell_bytes);
        }
    }
    scratch.clear();
    ValueRef::F64(value)
        .write_display(scratch)
        .unwrap_or_default();
    write_field_truncated(writer, scratch, max_cell_bytes)
}

#[inline]
fn write_delimited_value_ref<W: Write>(
    writer: &mut csv::Writer<W>,
    value: ValueRef<'_>,
    max_cell_bytes: usize,
    scratch: &mut String,
) -> Result<()> {
    match value {
        ValueRef::Null => writer.write_field("")?,
        ValueRef::Bool(v) => {
            write_field_truncated(writer, if v { "true" } else { "false" }, max_cell_bytes)?;
        }
        ValueRef::I8(v) => write_int_field(writer, v, max_cell_bytes)?,
        ValueRef::I16(v) => write_int_field(writer, v, max_cell_bytes)?,
        ValueRef::I32(v) => write_int_field(writer, v, max_cell_bytes)?,
        ValueRef::I64(v) => write_int_field(writer, v, max_cell_bytes)?,
        ValueRef::I128(v) => write_int_field(writer, v, max_cell_bytes)?,
        ValueRef::U8(v) => write_int_field(writer, v, max_cell_bytes)?,
        ValueRef::U16(v) => write_int_field(writer, v, max_cell_bytes)?,
        ValueRef::U32(v) => write_int_field(writer, v, max_cell_bytes)?,
        ValueRef::U64(v) => write_int_field(writer, v, max_cell_bytes)?,
        ValueRef::U128(v) => write_int_field(writer, v, max_cell_bytes)?,
        ValueRef::F32(v) => write_f32_field(writer, v, max_cell_bytes, scratch)?,
        ValueRef::F64(v) => write_f64_field(writer, v, max_cell_bytes, scratch)?,
        ValueRef::Str(text) | ValueRef::Json(text) => {
            write_field_truncated(writer, text, max_cell_bytes)?;
        }
        ValueRef::Decimal(v) => {
            let mut dbuf = [0u8; 40];
            write_field_truncated(writer, format_decimal(v, &mut dbuf), max_cell_bytes)?;
        }
        ValueRef::Date(v) => {
            let mut dbuf = [0u8; 10];
            if let Some(s) = format_date(v, &mut dbuf) {
                write_field_truncated(writer, s, max_cell_bytes)?;
            } else {
                scratch.clear();
                value.write_display(scratch).unwrap_or_default();
                write_field_truncated(writer, scratch, max_cell_bytes)?;
            }
        }
        ValueRef::Time(v) => {
            let mut tbuf = [0u8; 18];
            write_field_truncated(writer, format_time(v, &mut tbuf), max_cell_bytes)?;
        }
        ValueRef::DateTime(v) => {
            let mut dtbuf = [0u8; 32];
            if let Some(s) = format_datetime(v, &mut dtbuf) {
                write_field_truncated(writer, s, max_cell_bytes)?;
            } else {
                scratch.clear();
                value.write_display(scratch).unwrap_or_default();
                write_field_truncated(writer, scratch, max_cell_bytes)?;
            }
        }
        ValueRef::Uuid(v) => {
            let mut ubuf = [0u8; 36];
            write_field_truncated(
                writer,
                v.hyphenated().encode_lower(&mut ubuf),
                max_cell_bytes,
            )?;
        }
        other => {
            scratch.clear();
            other.write_display(scratch).unwrap_or_default();
            write_field_truncated(writer, scratch, max_cell_bytes)?;
        }
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn cell_oob(row: usize) -> crate::Error {
    DriverError::decode(format!("row index {row} out of bounds")).into()
}

#[inline]
fn write_delimited_column_cell<W: Write>(
    writer: &mut csv::Writer<W>,
    col: &ColumnData<'_>,
    row: usize,
    max_cell_bytes: usize,
    scratch: &mut String,
) -> Result<()> {
    match col {
        ColumnData::Null { len } => {
            if row >= *len {
                return Err(cell_oob(row));
            }
            writer.write_field("")?;
        }
        ColumnData::I64 { values, nulls } => {
            let &v = values.get(row).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                writer.write_field("")?;
            } else {
                write_int_field(writer, v, max_cell_bytes)?;
            }
        }
        ColumnData::I32 { values, nulls } => {
            let &v = values.get(row).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                writer.write_field("")?;
            } else {
                write_int_field(writer, v, max_cell_bytes)?;
            }
        }
        ColumnData::F64 { values, nulls } => {
            let &v = values.get(row).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                writer.write_field("")?;
            } else {
                write_f64_field(writer, v, max_cell_bytes, scratch)?;
            }
        }
        ColumnData::F32 { values, nulls } => {
            let &v = values.get(row).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                writer.write_field("")?;
            } else {
                write_f32_field(writer, v, max_cell_bytes, scratch)?;
            }
        }
        ColumnData::Bool(BoolColumn::Slice { values, nulls }) => {
            let &v = values.get(row).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                writer.write_field("")?;
            } else {
                write_field_truncated(writer, if v { "true" } else { "false" }, max_cell_bytes)?;
            }
        }
        ColumnData::Str(StrColumn::Packed {
            offsets,
            data,
            nulls,
        }) => {
            let &start = offsets.get(row).ok_or_else(|| cell_oob(row))?;
            let &end = offsets.get(row + 1).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                writer.write_field("")?;
            } else {
                let text = data.get(start..end).ok_or_else(|| cell_oob(row))?;
                write_field_truncated(writer, text, max_cell_bytes)?;
            }
        }
        ColumnData::Str(col) => match col.try_get(row)? {
            Some(text) => write_field_truncated(writer, text, max_cell_bytes)?,
            None => writer.write_field("")?,
        },
        other => {
            let val = other.get_value_ref(row)?;
            write_delimited_value_ref(writer, val, max_cell_bytes, scratch)?;
        }
    }
    Ok(())
}

async fn format_delimited(
    options: &FormatterOptions,
    delimiter: u8,
    quote_style: QuoteStyle,
    results: &mut Results<'_>,
    output: &mut Output,
) -> Result<u64> {
    let mut rows: u64 = 0;

    if let Query(query_result) = results {
        let schema = std::sync::Arc::clone(query_result.schema());
        let num_cols = schema.len();
        let mut writer = csv::WriterBuilder::new()
            .delimiter(delimiter)
            .quote_style(quote_style)
            .buffer_capacity(CSV_BUFFER_CAPACITY)
            .from_writer(output);

        if options.header {
            writer.write_record(schema.column_names())?;
        }

        let mut scratch = String::with_capacity(128);
        let mut used_batches = false;

        while let Some(batch) = query_result.next_batch().await? {
            used_batches = true;
            let mut cols: Vec<ColumnData<'_>> = Vec::with_capacity(num_cols);
            for c in 0..num_cols {
                cols.push(batch.column(c)?);
            }
            let num_rows = batch.num_rows();
            for r in 0..num_rows {
                for col in &cols {
                    write_delimited_column_cell(
                        &mut writer,
                        col,
                        r,
                        options.max_cell_bytes,
                        &mut scratch,
                    )?;
                }
                writer.write_record(None::<&[u8]>)?;
                rows += 1;
            }
        }

        if !used_batches {
            while let Some(row) = query_result.next().await? {
                for col in 0..num_cols {
                    write_delimited_value_ref(
                        &mut writer,
                        row.get_ref(col)?,
                        options.max_cell_bytes,
                        &mut scratch,
                    )?;
                }
                writer.write_record(None::<&[u8]>)?;
                rows += 1;
            }
        }
        writer.flush()?;
    }

    Ok(rows)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::Results::Execute;
    use crate::formatter::FormatterOptions;
    use crate::writers::Output;
    use indoc::indoc;
    use rsql_drivers::{
        ColumnChunk, MemoryQueryResult, ResultSchema, SingleChunkQueryResult, Value,
    };
    use std::time::Duration;

    #[tokio::test]
    async fn test_format_execute() -> Result<()> {
        let options = FormatterOptions {
            color: false,
            elapsed: Duration::from_nanos(9),
            ..Default::default()
        };
        let output = &mut Output::default();

        format(
            &options,
            b',',
            QuoteStyle::NonNumeric,
            &mut Execute(1),
            output,
        )
        .await
        .unwrap();

        let output = output.to_string().replace("\r\n", "\n");
        let expected = "1 row (9ns)\n";
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_format_query_no_header_no_footer() -> Result<()> {
        let options = FormatterOptions {
            color: false,
            elapsed: Duration::from_nanos(9),
            footer: false,
            header: false,
            ..Default::default()
        };
        let mut query_result = Query(Box::pin(MemoryQueryResult::new(
            vec!["id".to_string(), "data".to_string()],
            vec![vec![Value::I64(1), Value::String("foo".to_string())]],
        )));
        let output = &mut Output::default();

        format(
            &options,
            b',',
            QuoteStyle::NonNumeric,
            &mut query_result,
            output,
        )
        .await
        .unwrap();

        let output = output.to_string().replace("\r\n", "\n");
        let expected = indoc! {r#"
            1,"foo"
        "#};
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_format_query() -> Result<()> {
        let options = FormatterOptions {
            color: false,
            elapsed: Duration::from_nanos(9),
            ..Default::default()
        };
        let mut query_result = Query(Box::pin(MemoryQueryResult::new(
            vec!["id".to_string(), "data".to_string()],
            vec![
                vec![Value::I64(1), Value::Bytes(b"bytes".to_vec())],
                vec![Value::I64(2), Value::String("foo".to_string())],
                vec![Value::I64(3), Value::Null],
            ],
        )));
        let output = &mut Output::default();

        format(
            &options,
            b',',
            QuoteStyle::NonNumeric,
            &mut query_result,
            output,
        )
        .await
        .unwrap();

        let output = output.to_string().replace("\r\n", "\n");
        let expected = indoc! {r#"
            "id","data"
            1,"Ynl0ZXM="
            2,"foo"
            3,""
            3 rows (9ns)
        "#};
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_format_query_column_batch_path() -> Result<()> {
        let schema = ResultSchema::from_names(["id", "score", "name"]);
        let mut chunk = ColumnChunk::with_capacity(schema, 2);
        chunk.push_cell(0, ValueRef::I64(1));
        chunk.push_cell(1, ValueRef::F64(1.0));
        chunk.push_cell(2, ValueRef::Str("Alice"));
        chunk.finish_row();
        chunk.push_cell(0, ValueRef::I64(2));
        chunk.push_cell(1, ValueRef::F64(2.5));
        chunk.push_cell(2, ValueRef::Null);
        chunk.finish_row();

        let options = FormatterOptions {
            color: false,
            footer: false,
            ..Default::default()
        };
        let mut results = Query(Box::pin(SingleChunkQueryResult::new(chunk)));
        let output = &mut Output::default();
        format(&options, b',', QuoteStyle::NonNumeric, &mut results, output).await?;

        let output = output.to_string().replace("\r\n", "\n");
        let expected = indoc! {r#"
            "id","score","name"
            1,1,"Alice"
            2,2.5,""
        "#};
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_scientific_notation_floats_match_display() -> Result<()> {
        let schema = ResultSchema::from_names(["big", "small"]);
        let mut chunk = ColumnChunk::with_capacity(schema, 1);
        chunk.push_cell(0, ValueRef::F64(1e20));
        chunk.push_cell(1, ValueRef::F32(1e-6));
        chunk.finish_row();

        let options = FormatterOptions {
            color: false,
            footer: false,
            header: false,
            ..Default::default()
        };
        let mut results = Query(Box::pin(SingleChunkQueryResult::new(chunk)));
        let output = &mut Output::default();
        format(&options, b',', QuoteStyle::NonNumeric, &mut results, output).await?;

        let expected = format!("{},{}\n", 1e20f64, 1e-6f32);
        assert_eq!(output.to_string().replace("\r\n", "\n"), expected);
        Ok(())
    }

    fn render_delimited_value(val: ValueRef<'_>, max_bytes: usize) -> Result<String> {
        let mut out = Vec::new();
        let mut w = csv::WriterBuilder::new()
            .quote_style(QuoteStyle::Necessary)
            .from_writer(&mut out);
        let mut scratch = String::new();
        write_delimited_value_ref(&mut w, val, max_bytes, &mut scratch)?;
        w.write_record(None::<&[u8]>)?;
        w.flush()?;
        drop(w);
        Ok(String::from_utf8(out)?.trim_end_matches('\n').to_string())
    }

    #[test]
    fn test_write_delimited_value_ref_all_variants()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use jiff::civil::{Date, DateTime, Time};

        let neg_date = Date::constant(-44, 3, 15);
        let neg_dt = DateTime::constant(-44, 3, 15, 10, 20, 30, 0);

        let cases: Vec<(ValueRef<'_>, usize, &str)> = vec![
            (ValueRef::Null, 0, "\"\""),
            (ValueRef::Bool(true), 0, "true"),
            (ValueRef::Bool(false), 0, "false"),
            (ValueRef::Decimal("12.340".parse()?), 0, "12.340"),
            (
                ValueRef::Uuid("12345678-1234-5678-9012-123456789012".parse()?),
                0,
                "12345678-1234-5678-9012-123456789012",
            ),
            (ValueRef::I8(-1), 0, "-1"),
            (ValueRef::I16(-2), 0, "-2"),
            (ValueRef::I32(-3), 0, "-3"),
            (ValueRef::I64(-4), 0, "-4"),
            (ValueRef::I128(-5), 0, "-5"),
            (ValueRef::U8(1), 0, "1"),
            (ValueRef::U16(2), 0, "2"),
            (ValueRef::U32(3), 0, "3"),
            (ValueRef::U64(4), 0, "4"),
            (ValueRef::U128(5), 0, "5"),
            (ValueRef::F32(2.0), 0, "2"),
            (ValueRef::F32(1e-30), 0, "0.000000000000000000000000000001"),
            (ValueRef::F32(f32::NAN), 0, "NaN"),
            (ValueRef::F64(3.0), 0, "3"),
            (ValueRef::F64(f64::INFINITY), 0, "inf"),
            (ValueRef::Str("abcdef"), 3, "abc... [truncated 3 bytes]"),
            (ValueRef::Json(r#"{"a":1}"#), 0, "\"{\"\"a\"\":1}\""),
            (ValueRef::Date(Date::constant(2025, 1, 2)), 0, "2025-01-02"),
            (ValueRef::Date(neg_date), 0, "-000044-03-15"),
            (ValueRef::Time(Time::constant(12, 34, 56, 0)), 0, "12:34:56"),
            (
                ValueRef::DateTime(DateTime::constant(2025, 1, 2, 3, 4, 5, 0)),
                0,
                "2025-01-02T03:04:05",
            ),
            (ValueRef::DateTime(neg_dt), 0, "-000044-03-15T10:20:30"),
            (ValueRef::Bytes(b"hi"), 0, "aGk="),
        ];

        for (val, max_bytes, expected) in cases {
            assert_eq!(render_delimited_value(val, max_bytes)?, expected);
        }
        Ok(())
    }

    #[test]
    fn test_write_delimited_column_cell_all_variants_and_bounds() -> Result<()> {
        use rsql_drivers::NullBuffer;

        let nulls = NullBuffer::Bools(&[true, false]);

        let render = |col: &ColumnData<'_>, row: usize| -> Result<String> {
            let mut out = Vec::new();
            let mut w = csv::WriterBuilder::new()
                .quote_style(QuoteStyle::Necessary)
                .from_writer(&mut out);
            let mut scratch = String::new();
            write_delimited_column_cell(&mut w, col, row, 0, &mut scratch)?;
            w.write_record(None::<&[u8]>)?;
            w.flush()?;
            drop(w);
            Ok(String::from_utf8(out)
                .unwrap_or_default()
                .trim_end_matches('\n')
                .to_string())
        };

        let null_col = ColumnData::Null { len: 1 };
        assert_eq!(render(&null_col, 0)?, "\"\"");
        assert!(render(&null_col, 1).is_err());

        let i64_col = ColumnData::I64 {
            values: &[10, 20],
            nulls: Some(nulls),
        };
        assert_eq!(render(&i64_col, 0)?, "10");
        assert_eq!(render(&i64_col, 1)?, "\"\"");
        assert!(render(&i64_col, 2).is_err());

        let i32_col = ColumnData::I32 {
            values: &[3, 4],
            nulls: Some(nulls),
        };
        assert_eq!(render(&i32_col, 0)?, "3");
        assert_eq!(render(&i32_col, 1)?, "\"\"");
        assert!(render(&i32_col, 2).is_err());

        let f64_col = ColumnData::F64 {
            values: &[2.5, 3.5],
            nulls: Some(nulls),
        };
        assert_eq!(render(&f64_col, 0)?, "2.5");
        assert_eq!(render(&f64_col, 1)?, "\"\"");
        assert!(render(&f64_col, 2).is_err());

        let f32_col = ColumnData::F32 {
            values: &[1.5, 2.5],
            nulls: Some(nulls),
        };
        assert_eq!(render(&f32_col, 0)?, "1.5");
        assert_eq!(render(&f32_col, 1)?, "\"\"");
        assert!(render(&f32_col, 2).is_err());

        let bool_col = ColumnData::Bool(BoolColumn::Slice {
            values: &[true, false],
            nulls: Some(nulls),
        });
        assert_eq!(render(&bool_col, 0)?, "true");
        assert_eq!(render(&bool_col, 1)?, "\"\"");
        assert!(render(&bool_col, 2).is_err());

        let bool_false = ColumnData::Bool(BoolColumn::Slice {
            values: &[false],
            nulls: None,
        });
        assert_eq!(render(&bool_false, 0)?, "false");

        let packed_str = ColumnData::Str(StrColumn::Packed {
            offsets: &[0, 2, 2],
            data: "hi",
            nulls: Some(nulls),
        });
        assert_eq!(render(&packed_str, 0)?, "hi");
        assert_eq!(render(&packed_str, 1)?, "\"\"");
        assert!(render(&packed_str, 2).is_err());

        let off_str = ColumnData::Str(StrColumn::Offsets32 {
            offsets: &[0, 2, 2],
            data: b"ok",
            nulls: Some(nulls),
        });
        assert_eq!(render(&off_str, 0)?, "ok");
        assert_eq!(render(&off_str, 1)?, "\"\"");

        let fallback = ColumnData::U16 {
            values: &[9],
            nulls: None,
        };
        assert_eq!(render(&fallback, 0)?, "9");
        Ok(())
    }

    #[tokio::test]
    async fn row_writer_propagates_errors_while_streaming_large_cells() -> Result<()> {
        use crate::writers::FileWriter;
        let file = std::fs::File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))?;
        let mut output = Output::new(Box::new(FileWriter::new(file)));
        let options = FormatterOptions {
            max_cell_bytes: 0,
            ..Default::default()
        };
        let data = MemoryQueryResult::new(
            vec!["text".to_owned()],
            vec![vec![Value::String("x".repeat(3 * CSV_BUFFER_CAPACITY))]],
        );
        let mut results = Query(Box::pin(data));
        let error = format_delimited(
            &options,
            b',',
            QuoteStyle::Necessary,
            &mut results,
            &mut output,
        )
        .await
        .expect_err("read-only file");
        assert!(matches!(error, crate::Error::IoError(_)));
        Ok(())
    }
}
