use crate::Results::{Execute, Query};
use crate::error::Result;
use crate::formatter::FormatterOptions;
use crate::json_writer::{
    JSON_BUF_CAPACITY, maybe_flush, push_json_str, write_json_column_cell, write_json_value_ref,
};
use crate::writers::Output;
use crate::{Highlighter, Results};
use async_trait::async_trait;
use rsql_drivers::{ColumnData, QueryResultExt};
use std::io::Write;

/// A compact, token-efficient columnar JSON formatter without plain-text footers.
///
/// Streams rows directly through a 64 KiB buffer with `ColumnBatch` acceleration and zero
/// intermediate `Vec<Vec<Value>>` or `serde_json::Value` DOM allocations.
#[derive(Debug, Default)]
pub struct Formatter;

#[async_trait]
impl crate::Formatter for Formatter {
    fn identifier(&self) -> &'static str {
        "columnar"
    }

    async fn format<'a>(
        &self,
        options: &FormatterOptions,
        results: &mut Results<'a>,
        output: &mut Output,
    ) -> Result<()> {
        format_columnar(options, results, output).await
    }
}

pub(crate) async fn format_columnar(
    options: &FormatterOptions,
    results: &mut Results<'_>,
    output: &mut Output,
) -> Result<()> {
    let highlighter = Highlighter::new(options, "json");
    let highlight = highlighter.is_active();

    if highlight {
        let mut buf = Vec::with_capacity(4096);
        write_columnar_json(&mut buf, options, results).await?;
        let text = String::from_utf8(buf)?;
        writeln!(output, "{}", highlighter.highlight(text.as_str())?)?;
    } else {
        write_columnar_json(output, options, results).await?;
        writeln!(output)?;
    }

    output.flush()?;
    Ok(())
}

async fn write_columnar_json<W: Write>(
    writer: &mut W,
    options: &FormatterOptions,
    results: &mut Results<'_>,
) -> Result<()> {
    let mut buf = Vec::with_capacity(JSON_BUF_CAPACITY);

    match results {
        Query(query_result) => {
            let schema = std::sync::Arc::clone(query_result.schema());
            let num_cols = schema.len();

            buf.extend_from_slice(b"{\"columns\":[");
            for (idx, name) in schema.column_names().enumerate() {
                if idx > 0 {
                    buf.push(b',');
                }
                push_json_str(&mut buf, name);
            }
            buf.extend_from_slice(b"],\"rows\":[");

            let mut row_count: u64 = 0;
            let mut used_batches = false;

            while let Some(batch) = query_result.next_batch().await? {
                used_batches = true;
                let mut cols: Vec<ColumnData<'_>> = Vec::with_capacity(num_cols);
                for c in 0..num_cols {
                    cols.push(batch.column(c)?);
                }
                let num_rows = batch.num_rows();
                for r in 0..num_rows {
                    if row_count > 0 {
                        buf.push(b',');
                    }
                    buf.push(b'[');
                    for (c, col) in cols.iter().enumerate() {
                        if c > 0 {
                            buf.push(b',');
                        }
                        write_json_column_cell(&mut buf, col, r, options.max_cell_bytes, None)?;
                    }
                    buf.push(b']');
                    row_count += 1;
                    maybe_flush(&mut buf, writer)?;
                }
            }

            if !used_batches {
                while let Some(row) = query_result.next().await? {
                    if row_count > 0 {
                        buf.push(b',');
                    }
                    buf.push(b'[');
                    for idx in 0..num_cols {
                        if idx > 0 {
                            buf.push(b',');
                        }
                        let val = row.get_ref(idx)?;
                        write_json_value_ref(&mut buf, val, options.max_cell_bytes, None)?;
                    }
                    buf.push(b']');
                    row_count += 1;
                    maybe_flush(&mut buf, writer)?;
                }
            }

            let truncated = query_result.truncated();
            buf.extend_from_slice(b"],\"row_count\":");
            let mut ibuf = itoa::Buffer::new();
            buf.extend_from_slice(ibuf.format(row_count).as_bytes());
            buf.extend_from_slice(b",\"truncated\":");
            buf.extend_from_slice(if truncated { b"true" } else { b"false" });
        }
        Execute(rows_affected) => {
            buf.extend_from_slice(b"{\"rows_affected\":");
            let mut ibuf = itoa::Buffer::new();
            buf.extend_from_slice(ibuf.format(*rows_affected).as_bytes());
        }
    }

    if options.timer {
        let elapsed_ms = u64::try_from(options.elapsed.as_millis()).unwrap_or(u64::MAX);
        buf.extend_from_slice(b",\"elapsed_ms\":");
        let mut ibuf = itoa::Buffer::new();
        buf.extend_from_slice(ibuf.format(elapsed_ms).as_bytes());
    }
    buf.push(b'}');
    writer.write_all(&buf)?;
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::Formatter;
    use crate::Results::{Execute, Query};
    use crate::formatter::FormatterOptions;
    use crate::writers::Output;
    use rsql_drivers::{
        ColumnChunk, LimitQueryResult, MemoryQueryResult, ResultSchema, SingleChunkQueryResult,
        Value, ValueRef,
    };
    use serde_json::{Value as JsonValue, json};
    use std::time::Duration;

    #[tokio::test]
    async fn test_format_execute() -> anyhow::Result<()> {
        let options = FormatterOptions {
            color: false,
            timer: false,
            ..Default::default()
        };
        let output = &mut Output::default();

        let formatter = Formatter;
        formatter.format(&options, &mut Execute(7), output).await?;

        let parsed: JsonValue = serde_json::from_str(&output.to_string())?;
        assert_eq!(parsed, json!({"rows_affected": 7}));
        Ok(())
    }

    #[tokio::test]
    async fn test_format_query_and_truncation() -> anyhow::Result<()> {
        let options = FormatterOptions {
            color: false,
            timer: true,
            elapsed: Duration::from_millis(12),
            max_cell_bytes: 4,
            ..Default::default()
        };
        let inner = MemoryQueryResult::new(
            vec!["id".to_string(), "text".to_string()],
            vec![
                vec![Value::I64(1), Value::String("abcdefgh".to_string())],
                vec![Value::I64(2), Value::Null],
                vec![Value::I64(3), Value::String("extra".to_string())],
            ],
        );
        let limited = LimitQueryResult::new(inner, 2);
        let mut results = Query(Box::pin(limited));
        let output = &mut Output::default();

        let formatter = Formatter;
        formatter.format(&options, &mut results, output).await?;

        let parsed: JsonValue = serde_json::from_str(&output.to_string())?;
        assert_eq!(
            parsed,
            json!({
                "columns": ["id", "text"],
                "rows": [
                    [1, "abcd... [truncated 4 bytes]"],
                    [2, null]
                ],
                "row_count": 2,
                "truncated": true,
                "elapsed_ms": 12
            })
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_format_column_batch_with_limit() -> anyhow::Result<()> {
        let schema = ResultSchema::from_names(["id", "text"]);
        let mut chunk = ColumnChunk::with_capacity(schema, 3);
        chunk.push_cell(0, ValueRef::I64(1));
        chunk.push_cell(1, ValueRef::Str("abcdefgh"));
        chunk.finish_row();
        chunk.push_cell(0, ValueRef::I64(2));
        chunk.push_cell(1, ValueRef::Null);
        chunk.finish_row();
        chunk.push_cell(0, ValueRef::I64(3));
        chunk.push_cell(1, ValueRef::Str("extra"));
        chunk.finish_row();

        let limited = LimitQueryResult::new(SingleChunkQueryResult::new(chunk), 2);
        let mut results = Query(Box::pin(limited));
        let options = FormatterOptions {
            color: false,
            timer: false,
            max_cell_bytes: 4,
            ..Default::default()
        };
        let output = &mut Output::default();
        Formatter.format(&options, &mut results, output).await?;

        let parsed: JsonValue = serde_json::from_str(&output.to_string())?;
        assert_eq!(
            parsed,
            json!({
                "columns": ["id", "text"],
                "rows": [
                    [1, "abcd... [truncated 4 bytes]"],
                    [2, null]
                ],
                "row_count": 2,
                "truncated": true
            })
        );
        Ok(())
    }
}
