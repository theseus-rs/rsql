use crate::Results::{Execute, Query};
use crate::error::Result;
use crate::formatter::FormatterOptions;
use crate::truncate::TruncatedValueRef;
use crate::writers::Output;
use crate::{Highlighter, Results};
use async_trait::async_trait;
use rsql_drivers::{QueryResultExt, Row};
use serde::ser::SerializeSeq;
use serde::{Serialize, Serializer};
use std::io::Write;

/// A compact, token-efficient columnar JSON formatter without plain-text footers.
///
/// Streams rows directly into JSON without intermediate `Vec<Vec<Value>>` or `serde_json::Value`
/// DOM allocations.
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

struct StreamingRowArray<'a> {
    row: &'a dyn Row,
    num_cols: usize,
    max_cell_bytes: usize,
}

impl Serialize for StreamingRowArray<'_> {
    fn serialize<S>(&self, serializer: S) -> core::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(self.num_cols))?;
        for idx in 0..self.num_cols {
            let val = self.row.get_ref(idx).map_err(serde::ser::Error::custom)?;
            seq.serialize_element(&TruncatedValueRef::new(val, self.max_cell_bytes))?;
        }
        seq.end()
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
    match results {
        Query(query_result) => {
            let schema = std::sync::Arc::clone(query_result.schema());
            let num_cols = schema.len();

            writer.write_all(b"{\"columns\":")?;
            let col_names: Vec<&str> = schema.column_names().collect();
            serde_json::to_writer(&mut *writer, &col_names)?;
            writer.write_all(b",\"rows\":[")?;

            let mut row_count: u64 = 0;
            while let Some(row) = query_result.next().await? {
                if row_count > 0 {
                    writer.write_all(b",")?;
                }
                let arr = StreamingRowArray {
                    row,
                    num_cols,
                    max_cell_bytes: options.max_cell_bytes,
                };
                serde_json::to_writer(&mut *writer, &arr)?;
                row_count += 1;
            }

            let truncated = query_result.truncated();
            write!(
                writer,
                "],\"row_count\":{row_count},\"truncated\":{truncated}"
            )?;
        }
        Execute(rows_affected) => {
            write!(writer, "{{\"rows_affected\":{rows_affected}")?;
        }
    }

    if options.timer {
        let elapsed_ms = u64::try_from(options.elapsed.as_millis()).unwrap_or(u64::MAX);
        write!(writer, ",\"elapsed_ms\":{elapsed_ms}")?;
    }
    writer.write_all(b"}")?;
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::Formatter;
    use crate::Results::{Execute, Query};
    use crate::formatter::FormatterOptions;
    use crate::writers::Output;
    use rsql_drivers::{LimitQueryResult, MemoryQueryResult, Value};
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
}
