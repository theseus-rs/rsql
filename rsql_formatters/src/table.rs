use crate::Results;
use crate::Results::Query;
use crate::error::Result;
use crate::footer::write_footer;
use crate::formatter::{FormatterOptions, with_value_formatter};
use crate::truncate::{sanitize_terminal_text, truncate_str};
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
    format_with_escape(theme, options, results, output, false).await
}

#[cfg(feature = "markdown")]
pub(crate) async fn format_markdown(
    theme: Theme,
    options: &FormatterOptions,
    results: &mut Results<'_>,
    output: &mut Output,
) -> Result<()> {
    format_with_escape(theme, options, results, output, true).await
}

fn escape_markdown_cell(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '|' => out.push_str("&#124;"),
            '\\' => out.push_str("&#92;"),
            '`' => out.push_str("&#96;"),
            '[' => out.push_str("&#91;"),
            ']' => out.push_str("&#93;"),
            '!' => out.push_str("&#33;"),
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push_str("<br>");
            }
            '\n' => out.push_str("<br>"),
            other => out.push(other),
        }
    }
    out
}

fn format_table_text(text: &str, escape_markdown: bool) -> String {
    let sanitized = sanitize_terminal_text(text, true);
    if escape_markdown
        && sanitized.contains(['|', '\n', '\r', '&', '<', '>', '\\', '`', '[', ']', '!'])
    {
        escape_markdown_cell(sanitized.as_ref())
    } else {
        sanitized.into_owned()
    }
}

async fn format_with_escape(
    theme: Theme,
    options: &FormatterOptions,
    results: &mut Results<'_>,
    output: &mut Output,
    escape_markdown: bool,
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
            builder.push_record(
                schema
                    .column_names()
                    .map(|col| format_table_text(col, escape_markdown)),
            );
        }

        let col_aligns;
        (rows, col_aligns) = process_data(
            options,
            query_result,
            schema.len(),
            &mut builder,
            escape_markdown,
        )
        .await?;

        if options.header || rows > 0 {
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
    escape_markdown: bool,
) -> (String, bool) {
    let (text, is_numeric) = match val {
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
    };
    let text = format_table_text(&text, escape_markdown);
    (text, is_numeric)
}

async fn process_data(
    options: &FormatterOptions,
    query_result: &mut BoxQueryResult<'_>,
    num_cols: usize,
    builder: &mut Builder,
    escape_markdown: bool,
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
                    let (cell_text, is_numeric) = format_cell(
                        val,
                        value_formatter,
                        options.max_cell_bytes,
                        &mut scratch,
                        escape_markdown,
                    );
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
                    let (cell_text, is_numeric) = format_cell(
                        val,
                        value_formatter,
                        options.max_cell_bytes,
                        &mut scratch,
                        escape_markdown,
                    );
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

    #[tokio::test]
    async fn test_table_sanitizes_terminal_escapes_and_skips_headerless_empty_blank_line()
    -> Result<()> {
        let mut options = FormatterOptions {
            color: false,
            footer: false,
            header: false,
            locale: "en".to_string(),
            ..Default::default()
        };
        let mut empty = query_result_no_rows();
        let out = test_format(&mut options, &mut empty).await?;
        assert_eq!(out, "");

        let mut esc_opts = FormatterOptions {
            color: false,
            footer: false,
            header: true,
            locale: "en".to_string(),
            ..Default::default()
        };
        let mut esc_results = Query(Box::pin(MemoryQueryResult::new(
            vec!["h\x1b]0;title\x07".to_string()],
            vec![vec![Value::String(
                "\x1b[31mred\x1b[0m\u{009b}2J\roverwrite".to_string(),
            )]],
        )));
        let rendered = test_format(&mut esc_opts, &mut esc_results).await?;
        assert!(!rendered.contains('\x1b'), "{rendered:?}");
        assert!(!rendered.contains('\x07'), "{rendered:?}");
        assert!(!rendered.contains('\u{009b}'), "{rendered:?}");
        assert!(!rendered.contains('\r'), "{rendered:?}");
        Ok(())
    }
}
