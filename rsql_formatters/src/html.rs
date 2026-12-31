use crate::Results::{Execute, Query};
use crate::error::Result;
use crate::footer::write_footer;
use crate::formatter::FormatterOptions;
use crate::truncate::truncate_str;
use crate::writers::Output;
use crate::{Highlighter, Results};
use async_trait::async_trait;
use quick_xml::Writer;
use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
use rsql_drivers::{QueryResultExt, ValueRef};
use std::borrow::Cow;
use std::io::Write;

/// A formatter for HTML.
#[derive(Debug, Default)]
pub struct Formatter;

#[async_trait]
impl crate::Formatter for Formatter {
    fn identifier(&self) -> &'static str {
        "html"
    }

    async fn format<'a>(
        &self,
        options: &FormatterOptions,
        results: &mut Results<'a>,
        output: &mut Output,
    ) -> Result<()> {
        format_html(options, results, output).await
    }
}

pub(crate) async fn format_html(
    options: &FormatterOptions,
    results: &mut Results<'_>,
    output: &mut Output,
) -> Result<()> {
    let query_result = match results {
        Query(query_result) => query_result,
        Execute(_) => return write_footer(options, results, 0, output),
    };

    let highlighter = Highlighter::for_output(options, "html", output);
    let rows = if highlighter.is_active() {
        let mut raw_output = Output::default();
        let rows = write_html_body(&mut raw_output, options, query_result).await?;
        let html_output = raw_output.to_string();
        writeln!(output, "{}", highlighter.highlight(html_output.as_str())?)?;
        rows
    } else {
        let rows = write_html_body(output, options, query_result).await?;
        writeln!(output)?;
        rows
    };

    write_footer(options, results, rows, output)
}

fn sanitize_html_text(text: &str) -> Cow<'_, str> {
    if text.contains('\0') {
        Cow::Owned(text.replace('\0', ""))
    } else {
        Cow::Borrowed(text)
    }
}

async fn write_html_body<W: Write>(
    sink: &mut W,
    options: &FormatterOptions,
    query_result: &mut rsql_drivers::BoxQueryResult<'_>,
) -> Result<u64> {
    let schema = std::sync::Arc::clone(query_result.schema());
    let mut writer = Writer::new_with_indent(sink, ' ', 2);

    writer.write_event(Event::Start(BytesStart::new("table")))?;
    if options.header {
        writer.write_event(Event::Start(BytesStart::new("thead")))?;
        writer.write_event(Event::Start(BytesStart::new("tr")))?;
        for column in schema.column_names() {
            let safe_col = sanitize_html_text(column);
            writer.write_event(Event::Start(BytesStart::new("th")))?;
            writer.write_event(Event::Text(BytesText::new(safe_col.as_ref())))?;
            writer.write_event(Event::End(BytesEnd::new("th")))?;
        }
        writer.write_event(Event::End(BytesEnd::new("tr")))?;
        writer.write_event(Event::End(BytesEnd::new("thead")))?;
    }

    writer.write_event(Event::Start(BytesStart::new("tbody")))?;

    let mut rows: u64 = 0;
    let mut scratch = String::with_capacity(128);
    let num_cols = schema.len();
    while let Some(row) = query_result.next().await? {
        writer.write_event(Event::Start(BytesStart::new("tr")))?;

        for idx in 0..num_cols {
            match row.get_ref(idx)? {
                ValueRef::Null => {
                    writer.write_event(Event::Start(BytesStart::new("td")))?;
                    writer.write_event(Event::Text(BytesText::new("")))?;
                    writer.write_event(Event::End(BytesEnd::new("td")))?;
                }
                ValueRef::Str(text) | ValueRef::Json(text) => {
                    let string_value = truncate_str(text, options.max_cell_bytes);
                    let safe_text = sanitize_html_text(string_value.as_ref());
                    writer.write_event(Event::Start(BytesStart::new("td")))?;
                    writer.write_event(Event::Text(BytesText::new(safe_text.as_ref())))?;
                    writer.write_event(Event::End(BytesEnd::new("td")))?;
                }
                other => {
                    scratch.clear();
                    other.write_display(&mut scratch).unwrap_or_default();
                    let string_value = truncate_str(&scratch, options.max_cell_bytes);
                    let safe_text = sanitize_html_text(string_value.as_ref());
                    writer.write_event(Event::Start(BytesStart::new("td")))?;
                    writer.write_event(Event::Text(BytesText::new(safe_text.as_ref())))?;
                    writer.write_event(Event::End(BytesEnd::new("td")))?;
                }
            }
        }

        writer.write_event(Event::End(BytesEnd::new("tr")))?;
        rows += 1;
    }

    writer.write_event(Event::End(BytesEnd::new("tbody")))?;
    writer.write_event(Event::End(BytesEnd::new("table")))?;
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
            <table>
              <thead>
                <tr>
                  <th>id</th>
                  <th>data</th>
                </tr>
              </thead>
              <tbody>
                <tr>
                  <td>1</td>
                  <td>Ynl0ZXM=</td>
                </tr>
                <tr>
                  <td>2</td>
                  <td>foo</td>
                </tr>
                <tr>
                  <td>3</td>
                  <td></td>
                </tr>
              </tbody>
            </table>
            3 rows (9ns)
        "};
        assert_eq!(output, expected);
        Ok(())
    }
}
