use crate::Results;
use crate::Results::Query;
use crate::error::Result;
use crate::footer::write_footer;
use crate::formatter::{FormatterOptions, with_value_formatter};
use crate::truncate::truncate_str;
use crate::writers::Output;
use rsql_drivers::{BoxQueryResult, ColumnData, QueryResultExt, ValueFormatter, ValueRef};
use tabled::builder::Builder;
use tabled::settings::object::{Cell, Columns, Rows};
use tabled::settings::{Alignment, Theme};

/// Per-column alignment tracker avoiding per-cell `table.modify(Cell, ...)` calls for uniform
/// numeric columns while preserving exact cell-level right-alignment for mixed or nullable numeric
/// columns.
enum ColAlign {
    Empty,
    AllNumeric,
    AllNonNumeric,
    MixedNumericRows(Vec<usize>),
}

impl ColAlign {
    #[inline]
    fn record(&mut self, table_row: usize, first_data_row: usize, is_numeric: bool) {
        match self {
            Self::Empty => {
                *self = if is_numeric {
                    Self::AllNumeric
                } else {
                    Self::AllNonNumeric
                };
            }
            Self::AllNumeric => {
                if !is_numeric {
                    let numeric_rows: Vec<usize> = (first_data_row..table_row).collect();
                    *self = Self::MixedNumericRows(numeric_rows);
                }
            }
            Self::AllNonNumeric => {
                if is_numeric {
                    *self = Self::MixedNumericRows(vec![table_row]);
                }
            }
            Self::MixedNumericRows(rows) => {
                if is_numeric {
                    rows.push(table_row);
                }
            }
        }
    }
}

/// Format the results of a query into a table and write to the output.
///
/// Streams rows directly into the table builder without cloning intermediate `Vec<Vec<Value>>`,
/// hoists `ValueFormatter` lookup per batch when columnar batches are available, reuses a scratch
/// buffer for formatting, and uses column-level alignment for uniform numeric columns.
pub async fn format(
    theme: Theme,
    options: &FormatterOptions,
    results: &mut Results<'_>,
    output: &mut Output,
) -> Result<()> {
    let mut rows: u64 = 0;

    if let Query(query_result) = results {
        let schema = std::sync::Arc::clone(query_result.schema());
        if schema.is_empty() {
            write_footer(options, results, 0, output)?;
            return Ok(());
        }

        let mut builder = Builder::default();

        if options.header {
            builder.push_record(schema.column_names());
        }

        let col_aligns;
        (rows, col_aligns) =
            process_data(options, query_result, schema.len(), &mut builder).await?;

        let mut table = builder.build();
        table.with(theme);

        for (col, align) in col_aligns.into_iter().enumerate() {
            match align {
                ColAlign::AllNumeric => {
                    table.modify(Columns::new(col..=col), Alignment::right());
                }
                ColAlign::MixedNumericRows(numeric_rows) => {
                    for row_idx in numeric_rows {
                        table.modify(Cell::new(row_idx, col), Alignment::right());
                    }
                }
                ColAlign::Empty | ColAlign::AllNonNumeric => {}
            }
        }

        if options.header {
            table.modify(Rows::first(), Alignment::center());
        }

        writeln!(output, "{table}")?;
    }

    write_footer(options, results, rows, output)?;
    Ok(())
}

#[inline]
fn format_cell(
    val: ValueRef<'_>,
    value_formatter: &ValueFormatter,
    max_cell_bytes: usize,
    scratch: &mut String,
) -> (String, bool) {
    match val {
        ValueRef::Null => ("NULL".to_string(), false),
        ValueRef::Str(text) | ValueRef::Json(text) => {
            (truncate_str(text, max_cell_bytes).into_owned(), false)
        }
        other => {
            let is_numeric = other.is_numeric();
            scratch.clear();
            value_formatter
                .write_value_ref(&other, scratch)
                .unwrap_or_default();
            let text = truncate_str(scratch, max_cell_bytes).into_owned();
            (text, is_numeric)
        }
    }
}

async fn process_data(
    options: &FormatterOptions,
    query_result: &mut BoxQueryResult<'_>,
    num_cols: usize,
    builder: &mut Builder,
) -> Result<(u64, Vec<ColAlign>)> {
    let mut rows: u64 = 0;
    let first_data_row = usize::from(options.header);
    let mut col_aligns = Vec::with_capacity(num_cols);
    col_aligns.resize_with(num_cols, || ColAlign::Empty);
    let mut scratch = String::with_capacity(64);
    let mut used_batches = false;

    while let Some(batch) = query_result.next_batch().await? {
        used_batches = true;
        let mut cols: Vec<ColumnData<'_>> = Vec::with_capacity(num_cols);
        for c in 0..num_cols {
            cols.push(batch.column(c)?);
        }
        let num_rows = batch.num_rows();
        with_value_formatter(options.locale.as_str(), |value_formatter| {
            for r in 0..num_rows {
                let table_row = first_data_row + usize::try_from(rows)?;
                let mut row_data = Vec::with_capacity(num_cols);
                for (align, col) in col_aligns.iter_mut().zip(&cols) {
                    let val = col.get_value_ref(r)?;
                    let (cell_text, is_numeric) =
                        format_cell(val, value_formatter, options.max_cell_bytes, &mut scratch);
                    align.record(table_row, first_data_row, is_numeric);
                    row_data.push(cell_text);
                }
                rows += 1;
                builder.push_record(row_data);
            }
            Ok::<_, crate::Error>(())
        })??;
    }

    if !used_batches {
        while let Some(row) = query_result.next().await? {
            let table_row = first_data_row + usize::try_from(rows)?;
            let row_data = with_value_formatter(options.locale.as_str(), |value_formatter| {
                let mut row_data = Vec::with_capacity(num_cols);

                for (column, align) in col_aligns.iter_mut().enumerate() {
                    let val = row.get_ref(column)?;
                    let (cell_text, is_numeric) =
                        format_cell(val, value_formatter, options.max_cell_bytes, &mut scratch);
                    align.record(table_row, first_data_row, is_numeric);
                    row_data.push(cell_text);
                }

                Ok::<_, crate::Error>(row_data)
            })??;

            rows += 1;
            builder.push_record(row_data);
        }
    }

    Ok((rows, col_aligns))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Results::Execute;
    use crate::writers::Output;
    use indoc::indoc;
    use rsql_drivers::{
        ColumnChunk, MemoryQueryResult, ResultSchema, SingleChunkQueryResult, Value,
    };
    use std::time::Duration;
    use tabled::settings::Style;

    const COLUMN_HEADER: &str = "id";

    fn query_result_no_columns() -> Results<'static> {
        let query_result = MemoryQueryResult::new(vec![], vec![]);
        Query(Box::pin(query_result))
    }

    fn query_result_no_rows() -> Results<'static> {
        let query_result = MemoryQueryResult::new(vec![COLUMN_HEADER.to_string()], vec![]);
        Query(Box::pin(query_result))
    }

    fn query_result_one_row() -> Results<'static> {
        let query_result = MemoryQueryResult::new(
            vec![COLUMN_HEADER.to_string()],
            vec![vec![Value::I64(12345)]],
        );
        Query(Box::pin(query_result))
    }

    fn query_result_two_rows() -> Results<'static> {
        let query_result = MemoryQueryResult::new(
            vec![COLUMN_HEADER.to_string()],
            vec![vec![Value::Null], vec![Value::I64(12345)]],
        );
        Query(Box::pin(query_result))
    }

    fn query_result_number_and_string() -> Results<'static> {
        let query_result = MemoryQueryResult::new(
            vec![
                "number".to_string(),
                "string".to_string(),
                "text".to_string(),
            ],
            vec![vec![
                Value::I64(42),
                Value::String("foo".to_string()),
                Value::String("Lorem ipsum dolor sit amet".to_string()),
            ]],
        );
        Query(Box::pin(query_result))
    }

    async fn test_format(
        options: &mut FormatterOptions,
        results: &mut Results<'_>,
    ) -> Result<String> {
        let theme = Theme::from_style(Style::ascii());
        let output = &mut Output::default();
        options.elapsed = Duration::from_nanos(9);

        format(theme, options, results, output).await?;

        Ok(output.to_string().replace("\r\n", "\n"))
    }

    #[tokio::test]
    async fn test_execute_format() -> Result<()> {
        let mut options = FormatterOptions {
            color: false,
            locale: "en".to_string(),
            ..Default::default()
        };
        let mut results = Execute(42);

        let output = test_format(&mut options, &mut results).await?;
        let expected = "42 rows (9ns)\n";
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_query_format_no_rows() -> Result<()> {
        let mut options = FormatterOptions {
            color: false,
            locale: "en".to_string(),
            ..Default::default()
        };
        let mut results = query_result_no_rows();

        let output = test_format(&mut options, &mut results).await?;
        let expected = indoc! {r"
            +----+
            | id |
            +----+
            0 rows (9ns)
        "};
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_query_format_footer_no_timer() -> Result<()> {
        let mut options = FormatterOptions {
            color: false,
            footer: true,
            locale: "en".to_string(),
            timer: false,
            ..Default::default()
        };
        let mut results = query_result_no_rows();

        let output = test_format(&mut options, &mut results).await?;
        let expected = indoc! {r"
            +----+
            | id |
            +----+
            0 rows
        "};
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_query_format_two_rows_without_color() -> Result<()> {
        let mut options = FormatterOptions {
            color: false,
            locale: "en".to_string(),
            ..Default::default()
        };
        let mut results = query_result_two_rows();

        let output = test_format(&mut options, &mut results).await?;
        let expected = indoc! {r"
            +--------+
            |   id   |
            +--------+
            | NULL   |
            +--------+
            | 12,345 |
            +--------+
            2 rows (9ns)
        "};
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_query_format_two_rows_with_color() -> Result<()> {
        let mut options = FormatterOptions {
            color: true,
            locale: "en".to_string(),
            ..Default::default()
        };
        let mut results = query_result_two_rows();

        let output = test_format(&mut options, &mut results).await?;
        assert!(output.contains("id"));
        assert!(output.contains("NULL"));
        assert!(output.contains("12,345"));
        assert!(output.contains("2 rows"));
        assert!(output.contains("(9ns)"));
        Ok(())
    }

    #[tokio::test]
    async fn test_query_format_no_header_and_no_footer() -> Result<()> {
        let mut options = FormatterOptions {
            color: false,
            footer: false,
            header: false,
            locale: "en".to_string(),
            ..Default::default()
        };
        let mut results = query_result_one_row();

        let output = test_format(&mut options, &mut results).await?;
        let expected = indoc! {r"
            +--------+
            | 12,345 |
            +--------+
        "};
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_query_format_no_columns() -> Result<()> {
        let mut options = FormatterOptions {
            color: false,
            locale: "en".to_string(),
            ..Default::default()
        };
        let mut results = query_result_no_columns();

        let output = test_format(&mut options, &mut results).await?;
        let expected = indoc! {r"
            0 rows (9ns)
        "};
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_query_align_numbers_and_strings() -> Result<()> {
        let mut options = FormatterOptions {
            color: false,
            locale: "en".to_string(),
            ..Default::default()
        };
        let mut results = query_result_number_and_string();

        let output = test_format(&mut options, &mut results).await?;
        let expected = indoc! {r"
            +--------+--------+----------------------------+
            | number | string |            text            |
            +--------+--------+----------------------------+
            |     42 | foo    | Lorem ipsum dolor sit amet |
            +--------+--------+----------------------------+
            1 row (9ns)
        "};
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_query_format_column_batch_and_mixed_alignment() -> Result<()> {
        let schema = ResultSchema::from_names(["number", "nullable"]);
        let mut chunk = ColumnChunk::with_capacity(schema, 3);
        chunk.push_cell(0, ValueRef::I64(42));
        chunk.push_cell(1, ValueRef::I64(1000));
        chunk.finish_row();
        chunk.push_cell(0, ValueRef::I64(7));
        chunk.push_cell(1, ValueRef::Null);
        chunk.finish_row();
        chunk.push_cell(0, ValueRef::I64(8));
        chunk.push_cell(1, ValueRef::I64(2));
        chunk.finish_row();

        let mut options = FormatterOptions {
            color: false,
            locale: "en".to_string(),
            ..Default::default()
        };
        let mut results = Query(Box::pin(SingleChunkQueryResult::new(chunk)));
        let output = test_format(&mut options, &mut results).await?;
        let expected = indoc! {r"
            +--------+----------+
            | number | nullable |
            +--------+----------+
            |     42 |    1,000 |
            +--------+----------+
            |      7 | NULL     |
            +--------+----------+
            |      8 |        2 |
            +--------+----------+
            3 rows (9ns)
        "};
        assert_eq!(output, expected);
        Ok(())
    }

    #[test]
    fn mixed_alignment_tracks_only_numeric_rows() {
        let mut alignment = ColAlign::Empty;
        for (row, numeric) in [true, false, false, true].into_iter().enumerate() {
            alignment.record(row, 0, numeric);
        }
        assert!(matches!(alignment, ColAlign::MixedNumericRows(rows) if rows == [0, 3]));
    }
}
