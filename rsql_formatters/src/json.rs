use crate::Results::{Execute, Query};
use crate::error::Result;
use crate::footer::write_footer;
use crate::formatter::FormatterOptions;
use crate::truncate::truncate_value;
use crate::writers::Output;
use crate::{Highlighter, Results};
use async_trait::async_trait;
use indexmap::IndexMap;
use rsql_drivers::Value;
use serde_json::{json, to_string_pretty};
use std::io::Write;

/// A formatter for JSON.
#[derive(Debug, Default)]
pub struct Formatter;

#[async_trait]
impl crate::Formatter for Formatter {
    fn identifier(&self) -> &'static str {
        "json"
    }

    async fn format(
        &self,
        options: &FormatterOptions,
        results: &mut Results,
        output: &mut Output,
    ) -> Result<()> {
        format_json(options, false, results, output).await
    }
}

pub(crate) async fn format_json(
    options: &FormatterOptions,
    jsonl: bool,
    results: &mut Results,
    output: &mut Output,
) -> Result<()> {
    let highlighter = Highlighter::new(options, "json");
    let query_result = match results {
        Query(query_result) => query_result,
        Execute(rows_affected) => {
            if options.footer {
                return write_footer(options, results, 0, output).await;
            }
            let payload = json!({ "rows_affected": rows_affected }).to_string();
            writeln!(output, "{}", highlighter.highlight(payload.as_str())?)?;
            output.flush()?;
            return Ok(());
        }
    };

    let mut json_rows: Vec<IndexMap<&String, Value>> = Vec::new();
    let columns = query_result.columns().to_vec();
    let mut rows: u64 = 0;
    while let Some(row) = query_result.next().await {
        let mut json_row: IndexMap<&String, Value> = IndexMap::new();

        if rows > 0 && jsonl {
            writeln!(output)?;
        }

        for (column, data) in columns.iter().zip(row) {
            json_row.insert(column, truncate_value(data, options.max_cell_bytes));
        }
        if jsonl {
            let json = json!(json_row).to_string();
            write!(output, "{}", highlighter.highlight(json.as_str())?)?;
        } else {
            json_rows.push(json_row);
        }

        rows += 1;
    }

    if !jsonl {
        let json = to_string_pretty(&json!(json_rows))?;
        write!(output, "{}", highlighter.highlight(json.as_str())?)?;
    }

    writeln!(output)?;
    write_footer(options, results, rows, output).await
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
        let mut query_result = Query(Box::new(MemoryQueryResult::new(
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
        let mut query_result = Query(Box::new(MemoryQueryResult::new(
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
