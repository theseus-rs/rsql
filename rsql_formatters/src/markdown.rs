use crate::error::Result;
use crate::formatter::FormatterOptions;
use crate::writers::Output;
use crate::{Results, table};
use async_trait::async_trait;
use tabled::settings::{Style, Theme};

/// A formatter for markdown tables.
#[derive(Debug, Default)]
pub(crate) struct Formatter;

#[async_trait]
impl crate::Formatter for Formatter {
    fn identifier(&self) -> &'static str {
        "markdown"
    }

    async fn format<'a>(
        &self,
        options: &FormatterOptions,
        results: &mut Results<'a>,
        output: &mut Output,
    ) -> Result<()> {
        let mut theme = Theme::from_style(Style::markdown());
        if !options.header {
            theme.remove_horizontal_lines();
        }
        table::format_markdown(theme, options, results, output).await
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
        let query_result =
            MemoryQueryResult::new(vec!["id".to_string()], vec![vec![Value::I64(12345)]]);

        Results::Query(Box::pin(query_result))
    }

    #[tokio::test]
    async fn test_format() -> Result<()> {
        let options = FormatterOptions {
            color: false,
            elapsed: Duration::from_nanos(5678),
            ..Default::default()
        };
        let mut results = query_result();
        let output = &mut Output::default();
        let formatter = Formatter;

        formatter.format(&options, &mut results, output).await?;

        let plain_output = output.to_string().replace("\r\n", "\n");
        let expected = indoc! {r"
            |   id   |
            |--------|
            | 12,345 |
            1 row (5µs 678ns)
        "};
        assert_eq!(plain_output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_format_escapes_pipes_html_and_newlines() -> Result<()> {
        let options = FormatterOptions {
            color: false,
            footer: false,
            ..Default::default()
        };
        let mut results = Results::Query(Box::pin(MemoryQueryResult::new(
            vec!["a|b".to_string(), "note".to_string()],
            vec![vec![
                Value::String(r"x|y\z\|w".to_string()),
                Value::String("<b>hi & bye</b>\nline2\r\nline3".to_string()),
            ]],
        )));
        let output = &mut Output::default();
        Formatter.format(&options, &mut results, output).await?;
        let rendered = output.to_string().replace("\r\n", "\n");
        assert!(rendered.contains("a&#124;b"), "{rendered}");
        assert!(
            rendered.contains("x&#124;y&#92;z&#92;&#124;w"),
            "{rendered}"
        );
        assert!(
            rendered.contains("&lt;b&gt;hi &amp; bye&lt;/b&gt;<br>line2<br>line3"),
            "{rendered}"
        );
        // Must have exactly 3 table lines (header, separator, 1 data row)
        assert_eq!(rendered.lines().count(), 3, "{rendered}");

        // HIGH-15: Markdown images, links, and code spans must be neutralized
        let mut md_inject = Results::Query(Box::pin(MemoryQueryResult::new(
            vec!["val".to_string()],
            vec![vec![Value::String(
                "![img](https://evil.example) [click](https://evil.example) `a|b`".to_string(),
            )]],
        )));
        let md_out = &mut Output::default();
        Formatter.format(&options, &mut md_inject, md_out).await?;
        let md_rendered = md_out.to_string();
        assert!(!md_rendered.contains("!["), "{md_rendered}");
        assert!(!md_rendered.contains("[click]"), "{md_rendered}");
        assert!(!md_rendered.contains('`'), "{md_rendered}");

        // MEDIUM-25: header=false omits the row-1 separator between data rows
        let no_header_opts = FormatterOptions {
            color: false,
            footer: false,
            header: false,
            ..Default::default()
        };
        let mut two_rows = Results::Query(Box::pin(MemoryQueryResult::new(
            vec!["id".to_string()],
            vec![vec![Value::I64(1)], vec![Value::I64(2)]],
        )));
        let nh_out = &mut Output::default();
        Formatter
            .format(&no_header_opts, &mut two_rows, nh_out)
            .await?;
        assert_eq!(nh_out.to_string().lines().count(), 2, "{nh_out}");
        Ok(())
    }
}
