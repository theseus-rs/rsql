use crate::error::Result;
use crate::formatter::FormatterOptions;
use crate::writers::Output;
use crate::{Results, table};
use async_trait::async_trait;
use tabled::settings::{Style, Theme};

/// A formatter for psql tables.
#[derive(Debug, Default)]
pub(crate) struct Formatter;

#[async_trait]
impl crate::Formatter for Formatter {
    fn identifier(&self) -> &'static str {
        "psql"
    }

    async fn format<'a>(
        &self,
        options: &FormatterOptions,
        results: &mut Results<'a>,
        output: &mut Output,
    ) -> Result<()> {
        let mut theme = Theme::from_style(Style::psql());
        if !options.header {
            theme.remove_horizontal_lines();
        }
        table::format(theme, options, results, output).await
    }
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
                vec![Value::I64(5678), Value::String("bar".to_string())],
            ],
        );

        Results::Query(Box::pin(query_result))
    }

    #[tokio::test]
    async fn test_format() -> Result<()> {
        let options = FormatterOptions {
            color: false,
            elapsed: Duration::from_nanos(9),
            ..Default::default()
        };
        let mut results = query_result();
        let output = &mut Output::default();
        let formatter = Formatter;

        formatter.format(&options, &mut results, output).await?;

        let unicode_output = output.to_string().replace("\r\n", "\n");
        let expected = indoc! {r"
               id   | value 
             -------+-------
              1,234 | foo   
              5,678 | bar   
             2 rows (9ns)
        "};
        assert_eq!(unicode_output, expected);
        Ok(())
    }
}
