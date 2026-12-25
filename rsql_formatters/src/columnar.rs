use crate::Results::{Execute, Query};
use crate::error::Result;
use crate::formatter::FormatterOptions;
use crate::truncate::truncate_value;
use crate::writers::Output;
use crate::{Highlighter, Results};
use async_trait::async_trait;
use rsql_drivers::Value;
use serde_json::{Map, Value as JsonValue, json};
use std::io::Write;

/// A compact, token-efficient columnar JSON formatter without plain-text footers.
///
/// Query results are emitted as a single JSON object:
/// `{"columns":[...],"rows":[[...],...],"row_count":N,"truncated":false}`.
///
/// Non-query statements are emitted as:
/// `{"rows_affected":N}`.
#[derive(Debug, Default)]
pub struct Formatter;

#[async_trait]
impl crate::Formatter for Formatter {
    fn identifier(&self) -> &'static str {
        "columnar"
    }

    async fn format(
        &self,
        options: &FormatterOptions,
        results: &mut Results,
        output: &mut Output,
    ) -> Result<()> {
        format_columnar(options, results, output).await
    }
}

pub(crate) async fn format_columnar(
    options: &FormatterOptions,
    results: &mut Results,
    output: &mut Output,
) -> Result<()> {
    let highlighter = Highlighter::new(options, "json");
    let mut envelope = Map::new();

    match results {
        Query(query_result) => {
            let columns = query_result.columns().to_vec();
            let mut rows: Vec<Vec<Value>> = Vec::new();
            while let Some(row) = query_result.next().await {
                let truncated_row: Vec<Value> = row
                    .iter()
                    .map(|value| truncate_value(value, options.max_cell_bytes))
                    .collect();
                rows.push(truncated_row);
            }
            let row_count = rows.len();
            let truncated = query_result.truncated();

            envelope.insert("columns".to_string(), json!(columns));
            envelope.insert("rows".to_string(), json!(rows));
            envelope.insert("row_count".to_string(), json!(row_count));
            envelope.insert("truncated".to_string(), json!(truncated));
        }
        Execute(rows_affected) => {
            envelope.insert("rows_affected".to_string(), json!(rows_affected));
        }
    }

    if options.timer {
        let elapsed_ms = u64::try_from(options.elapsed.as_millis()).unwrap_or(u64::MAX);
        envelope.insert("elapsed_ms".to_string(), json!(elapsed_ms));
    }

    let json_text = JsonValue::Object(envelope).to_string();
    writeln!(output, "{}", highlighter.highlight(json_text.as_str())?)?;
    output.flush()?;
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
        let limited = LimitQueryResult::new(Box::new(inner), 2);
        let mut results = Query(Box::new(limited));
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
