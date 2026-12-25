use crate::Results::{Execute, Query};
use crate::error::Result;
use crate::footer::write_footer;
use crate::formatter::FormatterOptions;
use crate::truncate::TruncatedValueRef;
use crate::writers::Output;
use crate::{Highlighter, Results};
use async_trait::async_trait;
use rsql_drivers::{QueryResultExt, ResultSchema, Row};
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};
use serde_json::json;
use std::io::Write;

/// A formatter for JSON.
#[derive(Debug, Default)]
pub struct Formatter;

#[async_trait]
impl crate::Formatter for Formatter {
    fn identifier(&self) -> &'static str {
        "json"
    }

    async fn format<'a>(
        &self,
        options: &FormatterOptions,
        results: &mut Results<'a>,
        output: &mut Output,
    ) -> Result<()> {
        format_json(options, false, results, output).await
    }
}

struct StreamingRowObject<'a> {
    schema: &'a ResultSchema,
    row: &'a dyn Row,
    max_cell_bytes: usize,
}

impl Serialize for StreamingRowObject<'_> {
    fn serialize<S>(&self, serializer: S) -> core::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(self.schema.len()))?;
        for (idx, col) in self.schema.columns().iter().enumerate() {
            let val = self.row.get_ref(idx).map_err(serde::ser::Error::custom)?;
            map.serialize_entry(
                col.name(),
                &TruncatedValueRef::new(val, self.max_cell_bytes),
            )?;
        }
        map.end()
    }
}

pub(crate) async fn format_json(
    options: &FormatterOptions,
    jsonl: bool,
    results: &mut Results<'_>,
    output: &mut Output,
) -> Result<()> {
    let highlighter = Highlighter::new(options, "json");
    let query_result = match results {
        Query(query_result) => query_result,
        Execute(rows_affected) => {
            if options.footer {
                return write_footer(options, results, 0, output);
            }
            let payload = json!({ "rows_affected": rows_affected }).to_string();
            writeln!(output, "{}", highlighter.highlight(payload.as_str())?)?;
            output.flush()?;
            return Ok(());
        }
    };

    let schema = std::sync::Arc::clone(query_result.schema());
    let highlight = highlighter.is_active();
    let mut rows: u64 = 0;

    if jsonl {
        let mut line_buf = Vec::with_capacity(256);
        while let Some(row) = query_result.next().await? {
            if rows > 0 {
                writeln!(output)?;
            }
            let obj = StreamingRowObject {
                schema: &schema,
                row,
                max_cell_bytes: options.max_cell_bytes,
            };
            if highlight {
                line_buf.clear();
                serde_json::to_writer(&mut line_buf, &obj)?;
                let text =
                    std::str::from_utf8(&line_buf).map_err(|e| crate::Error::IoError(e.into()))?;
                write!(output, "{}", highlighter.highlight(text)?)?;
            } else {
                serde_json::to_writer(&mut *output, &obj)?;
            }
            rows += 1;
        }
        writeln!(output)?;
        return write_footer(options, results, rows, output);
    }

    // Pretty-printed JSON array streamed row-by-row with ZERO intermediate DOM or Value clones!
    if highlight {
        let mut buf = Vec::with_capacity(4096);
        rows = write_pretty_json_array(&mut buf, query_result, &schema, options.max_cell_bytes)
            .await?;
        let text = String::from_utf8(buf)?;
        write!(output, "{}", highlighter.highlight(text.as_str())?)?;
    } else {
        rows =
            write_pretty_json_array(output, query_result, &schema, options.max_cell_bytes).await?;
    }

    writeln!(output)?;
    write_footer(options, results, rows, output)
}

async fn write_pretty_json_array<W: Write>(
    writer: &mut W,
    query_result: &mut rsql_drivers::BoxQueryResult<'_>,
    schema: &ResultSchema,
    max_cell_bytes: usize,
) -> Result<u64> {
    let mut rows: u64 = 0;
    let mut row_buf = Vec::with_capacity(256);

    while let Some(row) = query_result.next().await? {
        if rows == 0 {
            writer.write_all(b"[\n")?;
        } else {
            writer.write_all(b",\n")?;
        }
        row_buf.clear();
        let obj = StreamingRowObject {
            schema,
            row,
            max_cell_bytes,
        };
        serde_json::to_writer_pretty(&mut row_buf, &obj)?;
        // Indent every line of the object by 2 spaces to match `serde_json::to_string_pretty(&array)`.
        for (line_idx, line) in row_buf.split(|&b| b == b'\n').enumerate() {
            if line_idx > 0 {
                writer.write_all(b"\n")?;
            }
            writer.write_all(b"  ")?;
            writer.write_all(line)?;
        }
        rows += 1;
    }

    if rows == 0 {
        writer.write_all(b"[]")?;
    } else {
        writer.write_all(b"\n]")?;
    }
    Ok(rows)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::Formatter;
    use crate::Results::{Execute, Query};
    use crate::formatter::FormatterOptions;
    use crate::writers::Output;
    use indoc::indoc;
    use rsql_drivers::{MemoryQueryResult, Value};
    use std::time::Duration;

    #[tokio::test]
    async fn test_format_execute() -> anyhow::Result<()> {
        let options = FormatterOptions {
            color: false,
            elapsed: Duration::from_nanos(9),
            ..Default::default()
        };
        let output = &mut Output::default();

        let formatter = Formatter;
        formatter.format(&options, &mut Execute(1), output).await?;

        let output = output.to_string().replace("\r\n", "\n");
        let expected = "1 row (9ns)\n";
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_format_query() -> anyhow::Result<()> {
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

        let formatter = Formatter;
        formatter
            .format(&options, &mut query_result, output)
            .await?;

        let output = output.to_string().replace("\r\n", "\n");
        let expected = indoc! {r#"
          [
            {
              "id": 1,
              "data": "Ynl0ZXM="
            },
            {
              "id": 2,
              "data": "foo"
            },
            {
              "id": 3,
              "data": null
            }
          ]
          3 rows (9ns)
        "#};
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_format_execute_without_footer() -> anyhow::Result<()> {
        let options = FormatterOptions {
            color: false,
            footer: false,
            ..Default::default()
        };
        let output = &mut Output::default();

        let formatter = Formatter;
        formatter.format(&options, &mut Execute(5), output).await?;

        let parsed: serde_json::Value = serde_json::from_str(&output.to_string())?;
        assert_eq!(parsed, json!({"rows_affected": 5}));
        Ok(())
    }

    #[tokio::test]
    async fn test_format_query_max_cell_bytes() -> anyhow::Result<()> {
        let options = FormatterOptions {
            color: false,
            footer: false,
            max_cell_bytes: 5,
            ..Default::default()
        };
        let mut query_result = Query(Box::pin(MemoryQueryResult::new(
            vec!["text".to_string()],
            vec![vec![Value::String("hello world".to_string())]],
        )));
        let output = &mut Output::default();

        let formatter = Formatter;
        formatter
            .format(&options, &mut query_result, output)
            .await?;

        let parsed: serde_json::Value = serde_json::from_str(&output.to_string())?;
        assert_eq!(parsed, json!([{"text": "hello... [truncated 6 bytes]"}]));
        Ok(())
    }
}
