use crate::Results;
use crate::Results::{Execute, Query};
use crate::error::Result;
use crate::footer::write_footer;
use crate::formatter::FormatterOptions;
use crate::highlighter::Highlighter;
use crate::truncate::{TruncatedValueRef, deduplicate_column_names};
use crate::writers::Output;
use async_trait::async_trait;
use rsql_drivers::{QueryResultExt, Row};
use serde::ser::SerializeMap;
use serde::{Serialize, Serializer};

/// A formatter for YAML.
#[derive(Debug, Default)]
pub struct Formatter;

#[async_trait]
impl crate::Formatter for Formatter {
    fn identifier(&self) -> &'static str {
        "yaml"
    }

    async fn format<'a>(
        &self,
        options: &FormatterOptions,
        results: &mut Results<'a>,
        output: &mut Output,
    ) -> Result<()> {
        format_yaml(options, results, output).await
    }
}

struct StreamingYamlRow<'a> {
    column_names: &'a [String],
    row: &'a dyn Row,
    max_cell_bytes: usize,
}

impl Serialize for StreamingYamlRow<'_> {
    fn serialize<S>(&self, serializer: S) -> core::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut map = serializer.serialize_map(Some(self.column_names.len()))?;
        for (idx, col_name) in self.column_names.iter().enumerate() {
            let val = self.row.get_ref(idx).map_err(serde::ser::Error::custom)?;
            map.serialize_entry(
                col_name.as_str(),
                &TruncatedValueRef::new(val, self.max_cell_bytes),
            )?;
        }
        map.end()
    }
}

pub(crate) async fn format_yaml(
    options: &FormatterOptions,
    results: &mut Results<'_>,
    output: &mut Output,
) -> Result<()> {
    let query_result = match results {
        Query(query_result) => query_result,
        Execute(_) => return write_footer(options, results, 0, output),
    };

    let schema = std::sync::Arc::clone(query_result.schema());
    let column_names = deduplicate_column_names(schema.column_names());
    let highlighter = Highlighter::for_output(options, "yaml", output);
    let highlight = highlighter.is_active();
    let mut rows: u64 = 0;

    // Stream each row as a 1-element YAML sequence (`- key: val\n  ...`) so peak RAM stays O(1)!
    while let Some(row) = query_result.next().await? {
        let item = [StreamingYamlRow {
            column_names: &column_names,
            row,
            max_cell_bytes: options.max_cell_bytes,
        }];
        let yaml = serde_saphyr::to_string(&item)?;
        if highlight {
            write!(output, "{}", highlighter.highlight(yaml.as_str())?)?;
        } else {
            write!(output, "{yaml}")?;
        }
        rows += 1;
    }

    if rows == 0 {
        if highlight {
            write!(output, "{}", highlighter.highlight("[]\n")?)?;
        } else {
            writeln!(output, "[]")?;
        }
    }

    write_footer(options, results, rows, output)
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
    async fn test_format_execute() -> Result<()> {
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

        let formatter = Formatter;
        formatter
            .format(&options, &mut query_result, output)
            .await?;

        let output = output.to_string().replace("\r\n", "\n");
        let expected = indoc! {r"
            - id: 1
              data: Ynl0ZXM=
            - id: 2
              data: foo
            - id: 3
              data: null
            3 rows (9ns)
        "};
        assert_eq!(output, expected);

        // MEDIUM-25: duplicate column names are deduplicated & 0-row emits []
        let mut dup_qr = Query(Box::pin(MemoryQueryResult::new(
            vec!["id".to_string(), "id".to_string(), "id_2".to_string()],
            vec![vec![Value::I64(1), Value::I64(2), Value::I64(3)]],
        )));
        let no_footer = FormatterOptions {
            color: false,
            footer: false,
            ..Default::default()
        };
        let dup_out = &mut Output::default();
        formatter.format(&no_footer, &mut dup_qr, dup_out).await?;
        let parsed: serde_json::Value = serde_saphyr::from_str(&dup_out.to_string())?;
        assert_eq!(parsed, serde_json::json!([{"id": 1, "id_3": 2, "id_2": 3}]));

        let mut empty_qr = Query(Box::pin(MemoryQueryResult::new(
            vec!["id".to_string()],
            vec![],
        )));
        let empty_out = &mut Output::default();
        formatter
            .format(&no_footer, &mut empty_qr, empty_out)
            .await?;
        assert_eq!(empty_out.to_string().replace("\r\n", "\n"), "[]\n");
        Ok(())
    }
}
