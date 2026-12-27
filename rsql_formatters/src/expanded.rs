use crate::Results;
use crate::Results::Query;
use crate::error::Result;
use crate::footer::write_footer;
use crate::formatter::{FormatterOptions, with_integer_formatter, with_value_formatter};
use crate::truncate::{truncate_str, truncate_string_owned};
use crate::writers::Output;
use async_trait::async_trait;
use rsql_drivers::{BoxQueryResult, QueryResultExt, ValueRef};
use tabled::tables::ExtendedTable;

/// A formatter for expanded tables.
#[derive(Debug, Default)]
pub(crate) struct Formatter;

#[async_trait]
impl crate::Formatter for Formatter {
    fn identifier(&self) -> &'static str {
        "expanded"
    }

    async fn format<'a>(
        &self,
        options: &FormatterOptions,
        results: &mut Results<'a>,
        output: &mut Output,
    ) -> Result<()> {
        let mut rows: u64 = 0;

        if let Query(query_result) = results {
            let schema = std::sync::Arc::clone(query_result.schema());
            if schema.is_empty() {
                write_footer(options, results, 0, output)?;
                return Ok(());
            }
            let mut data: Vec<Vec<String>> = Vec::new();
            data.push(schema.column_names().map(ToString::to_string).collect());
            rows = process_data(options, query_result, schema.len(), &mut data).await?;
            let locale = options.locale.clone();
            let table = ExtendedTable::from(data).template(move |index| {
                let record = with_integer_formatter(&locale, |vf| vf.format_integer(index + 1))
                    .unwrap_or_else(|_| (index + 1).to_string());
                t!("expanded_record", locale = &locale, record = record).to_string()
            });

            writeln!(output, "{table}")?;
        }

        write_footer(options, results, rows, output)?;
        Ok(())
    }
}

async fn process_data(
    options: &FormatterOptions,
    query_result: &mut BoxQueryResult<'_>,
    num_cols: usize,
    data: &mut Vec<Vec<String>>,
) -> Result<u64> {
    let mut rows: u64 = 0;
    while let Some(row) = query_result.next().await? {
        let row_data = with_value_formatter(options.locale.as_str(), |value_formatter| {
            let mut row_data = Vec::with_capacity(num_cols);

            for column in 0..num_cols {
                let cell = match row.get_ref(column)? {
                    ValueRef::Null => "NULL".to_string(),
                    ValueRef::Str(text) | ValueRef::Json(text) => {
                        truncate_str(text, options.max_cell_bytes).into_owned()
                    }
                    other => {
                        let formatted = value_formatter.format_value_ref(&other);
                        truncate_string_owned(formatted, options.max_cell_bytes)
                    }
                };
                row_data.push(cell);
            }

            Ok::<_, crate::Error>(row_data)
        })??;

        rows += 1;
        data.push(row_data);
    }

    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Formatter;
    use crate::writers::Output;
    use indoc::indoc;
    use rsql_drivers::{MemoryQueryResult, Value};
    use std::time::Duration;

    fn query_result() -> Results<'static> {
        let query_result = MemoryQueryResult::new(
            vec!["id".to_string(), "value".to_string()],
            vec![
                vec![Value::I64(1234), Value::String("foo".to_string())],
                vec![Value::I64(5678), Value::Null],
            ],
        );

        Query(Box::pin(query_result))
    }

    #[tokio::test]
    async fn test_format() -> anyhow::Result<()> {
        let options = FormatterOptions {
            color: false,
            elapsed: Duration::from_nanos(9),
            ..Default::default()
        };
        let mut results = query_result();
        let output = &mut Output::default();
        let formatter = Formatter;

        formatter.format(&options, &mut results, output).await?;

        let expanded_output = output.to_string().replace("\r\n", "\n");
        let expected = indoc! {r"
            -[ RECORD 1 ]-
            id    | 1,234
            value | foo
            -[ RECORD 2 ]-
            id    | 5,678
            value | NULL
            2 rows (9ns)
        "};
        assert_eq!(expanded_output, expected);
        Ok(())
    }
}
