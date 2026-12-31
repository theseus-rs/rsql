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

/// A formatter for XML.
#[derive(Debug, Default)]
pub struct Formatter;

#[async_trait]
impl crate::Formatter for Formatter {
    fn identifier(&self) -> &'static str {
        "xml"
    }

    async fn format<'a>(
        &self,
        options: &FormatterOptions,
        results: &mut Results<'a>,
        output: &mut Output,
    ) -> Result<()> {
        format_xml(options, results, output).await
    }
}

pub(crate) async fn format_xml(
    options: &FormatterOptions,
    results: &mut Results<'_>,
    output: &mut Output,
) -> Result<()> {
    let query_result = match results {
        Query(query_result) => query_result,
        Execute(_) => return write_footer(options, results, 0, output),
    };

    let highlighter = Highlighter::for_output(options, "xml", output);
    let rows = if highlighter.is_active() {
        let mut raw_output = Output::default();
        let rows = write_xml_body(&mut raw_output, options, query_result).await?;
        let xml_output = raw_output.to_string();
        writeln!(output, "{}", highlighter.highlight(xml_output.as_str())?)?;
        rows
    } else {
        let rows = write_xml_body(output, options, query_result).await?;
        writeln!(output)?;
        rows
    };

    write_footer(options, results, rows, output)
}

const fn is_xml_name_start_char(ch: char) -> bool {
    matches!(
        ch,
        'A'..='Z'
            | '_'
            | 'a'..='z'
            | '\u{C0}'..='\u{D6}'
            | '\u{D8}'..='\u{F6}'
            | '\u{F8}'..='\u{2FF}'
            | '\u{370}'..='\u{37D}'
            | '\u{37F}'..='\u{1FFF}'
            | '\u{200C}'..='\u{200D}'
            | '\u{2070}'..='\u{218F}'
            | '\u{2C00}'..='\u{2FEF}'
            | '\u{3001}'..='\u{D7FF}'
            | '\u{F900}'..='\u{FDCF}'
            | '\u{FDF0}'..='\u{FFFD}'
            | '\u{10000}'..='\u{EFFFF}'
    )
}

const fn is_xml_name_char(ch: char) -> bool {
    is_xml_name_start_char(ch)
        || matches!(
            ch,
            '-' | '.' | '0'..='9' | '\u{B7}' | '\u{0300}'..='\u{036F}' | '\u{203F}'..='\u{2040}'
        )
}

fn starts_with_xml_reserved(name: &str) -> bool {
    name.len() >= 3
        && name
            .get(..3)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("xml"))
}

const fn is_valid_xml_char(ch: char) -> bool {
    matches!(
        ch,
        '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..='\u{10FFFF}'
    )
}

fn sanitize_xml_text(text: &str) -> Cow<'_, str> {
    if text.chars().all(is_valid_xml_char) {
        return Cow::Borrowed(text);
    }
    let sanitized: String = text
        .chars()
        .map(|ch| {
            if is_valid_xml_char(ch) {
                ch
            } else {
                '\u{FFFD}'
            }
        })
        .collect();
    Cow::Owned(sanitized)
}

fn sanitize_xml_name(name: &str) -> Cow<'_, str> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Cow::Borrowed("_");
    };
    if is_xml_name_start_char(first)
        && chars.all(is_xml_name_char)
        && !starts_with_xml_reserved(name)
    {
        return Cow::Borrowed(name);
    }

    let mut sanitized = String::with_capacity(name.len() + 2);
    if is_xml_name_start_char(first) {
        sanitized.push(first);
    } else if is_xml_name_char(first) {
        sanitized.push('_');
        sanitized.push(first);
    } else {
        sanitized.push('_');
    }

    for ch in name.chars().skip(1) {
        if is_xml_name_char(ch) {
            sanitized.push(ch);
        } else {
            sanitized.push('_');
        }
    }
    if starts_with_xml_reserved(&sanitized) {
        sanitized.insert(0, '_');
    }
    Cow::Owned(sanitized)
}

async fn write_xml_body<W: Write>(
    sink: &mut W,
    options: &FormatterOptions,
    query_result: &mut rsql_drivers::BoxQueryResult<'_>,
) -> Result<u64> {
    let schema = std::sync::Arc::clone(query_result.schema());
    let columns: Vec<Cow<'_, str>> = schema
        .columns()
        .iter()
        .map(|col| sanitize_xml_name(col.name()))
        .collect();
    let mut writer = Writer::new_with_indent(sink, ' ', 2);
    writer.write_event(Event::Start(BytesStart::new("results")))?;

    let mut rows: u64 = 0;
    let mut scratch = String::with_capacity(128);
    while let Some(row) = query_result.next().await? {
        writer.write_event(Event::Start(BytesStart::new("row")))?;
        for (idx, column) in columns.iter().enumerate() {
            let column = column.as_ref();
            match row.get_ref(idx)? {
                ValueRef::Null => {
                    writer.write_event(Event::Empty(BytesStart::new(column)))?;
                }
                ValueRef::Str(text) | ValueRef::Json(text) => {
                    let string_value = truncate_str(text, options.max_cell_bytes);
                    let safe_text = sanitize_xml_text(string_value.as_ref());
                    writer.write_event(Event::Start(BytesStart::new(column)))?;
                    writer.write_event(Event::Text(BytesText::new(safe_text.as_ref())))?;
                    writer.write_event(Event::End(BytesEnd::new(column)))?;
                }
                other => {
                    scratch.clear();
                    other.write_display(&mut scratch).unwrap_or_default();
                    let string_value = truncate_str(&scratch, options.max_cell_bytes);
                    let safe_text = sanitize_xml_text(string_value.as_ref());
                    writer.write_event(Event::Start(BytesStart::new(column)))?;
                    writer.write_event(Event::Text(BytesText::new(safe_text.as_ref())))?;
                    writer.write_event(Event::End(BytesEnd::new(column)))?;
                }
            }
        }
        writer.write_event(Event::End(BytesEnd::new("row")))?;
        rows += 1;
    }
    writer.write_event(Event::End(BytesEnd::new("results")))?;
    Ok(rows)
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::Formatter;
    use crate::Results::{Execute, Query};
    use crate::formatter::FormatterOptions;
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
            <results>
              <row>
                <id>1</id>
                <data>Ynl0ZXM=</data>
              </row>
              <row>
                <id>2</id>
                <data>foo</data>
              </row>
              <row>
                <id>3</id>
                <data/>
              </row>
            </results>
            3 rows (9ns)
        "};
        assert_eq!(output, expected);
        Ok(())
    }

    #[tokio::test]
    async fn test_format_query_sanitizes_invalid_xml_column_names() -> Result<()> {
        let options = FormatterOptions {
            color: false,
            footer: false,
            ..Default::default()
        };
        let mut query_result = Query(Box::pin(MemoryQueryResult::new(
            vec![
                "COUNT(*)".to_string(),
                "a><injected/>".to_string(),
                "123col".to_string(),
                String::new(),
            ],
            vec![vec![
                Value::I64(42),
                Value::String("safe".to_string()),
                Value::I64(1),
                Value::Null,
            ]],
        )));
        let output = &mut Output::default();

        let formatter = Formatter;
        formatter
            .format(&options, &mut query_result, output)
            .await?;

        let xml = output.to_string().replace("\r\n", "\n");
        assert!(!xml.contains("<injected/>"));
        assert!(!xml.contains("<COUNT(*)>"));
        assert!(xml.contains("<COUNT___>42</COUNT___>"));
        assert!(xml.contains("<a__injected__>safe</a__injected__>"));
        assert!(xml.contains("<_123col>1</_123col>"));
        assert!(xml.contains("<_/>"));

        // Verify the resulting XML parses cleanly without well-formedness errors
        let mut reader = quick_xml::Reader::from_str(&xml);
        let mut buf = Vec::new();
        loop {
            match reader.read_event_into(&mut buf) {
                Ok(Event::Eof) => break,
                Ok(_) => {}
                Err(error) => panic!("expected well-formed XML, got error: {error}\n{xml}"),
            }
            buf.clear();
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_format_query_sanitizes_control_chars_and_xml_reserved_names() -> Result<()> {
        let options = FormatterOptions {
            color: false,
            footer: false,
            ..Default::default()
        };
        let mut query_result = Query(Box::pin(MemoryQueryResult::new(
            vec!["xmlns".to_string(), "XMLData".to_string()],
            vec![vec![
                Value::String("ok\x00\x07\x0B\x0C\x1F\t\n\r".to_string()),
                Value::String("clean".to_string()),
            ]],
        )));
        let output = &mut Output::default();
        Formatter
            .format(&options, &mut query_result, output)
            .await?;
        let xml = output.to_string().replace("\r\n", "\n");
        assert!(xml.contains("<_xmlns>"));
        assert!(xml.contains("<_XMLData>clean</_XMLData>"));
        assert!(!xml.contains('\x00'));
        assert!(!xml.contains('\x07'));
        assert!(!xml.contains('\x0B'));
        assert!(!xml.contains('\x0C'));
        assert!(!xml.contains('\x1F'));
        assert!(xml.contains('\t'));
        assert!(xml.contains('\u{FFFD}'));
        Ok(())
    }
}
