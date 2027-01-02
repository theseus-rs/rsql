use crate::Results::{Execute, Query};
use crate::error::Result;
use crate::formatter::with_integer_formatter;
use crate::writers::Output;
use crate::{FormatterOptions, Results};
use jiff::SignedDuration;
use std::io::Write;

/// Display the footer of the result set.
///
/// Uses a thread-local cached `ValueFormatter::integer_only` to avoid constructing unnecessary
/// date/time ICU formatters.
pub fn write_footer(
    options: &FormatterOptions,
    results: &Results<'_>,
    query_rows: u64,
    output: &mut Output,
) -> Result<()> {
    if !options.footer {
        output.flush()?;
        return Ok(());
    }

    let (display_rows, rows_affected) = match results {
        Execute(rows_affected) => (options.changes, *rows_affected),
        Query(_query_result) => (options.rows, query_rows),
    };
    let locale = &options.locale;
    let rows = with_integer_formatter(locale, |value_formatter| {
        value_formatter.format_integer(rows_affected)
    })?;
    let mut rows_label = if !display_rows {
        String::new()
    } else if rows_affected == 1 {
        t!("row", locale = locale, rows = rows).to_string()
    } else {
        t!("rows", locale = locale, rows = rows).to_string()
    };
    if display_rows && results.is_truncated() {
        rows_label.push_str(" (truncated)");
    }
    let elapsed_display = if options.timer {
        let elapsed = SignedDuration::new(
            i64::try_from(options.elapsed.as_secs())?,
            i32::try_from(options.elapsed.subsec_nanos())?,
        );
        let elapsed = format!("{elapsed:#}");
        t!("elapsed_format", locale = locale, elapsed = elapsed).to_string()
    } else {
        String::new()
    };

    if rows_label.is_empty() && elapsed_display.is_empty() {
        output.flush()?;
        return Ok(());
    }

    let styled_elapsed = if options.color && output.supports_color() && !elapsed_display.is_empty()
    {
        format!("\x1b[2m{elapsed_display}\x1b[0m")
    } else {
        elapsed_display
    };
    let footer = t!(
        "footer_format",
        locale = locale,
        rows = rows_label,
        elapsed = styled_elapsed
    )
    .trim()
    .to_string();
    if !footer.is_empty() {
        writeln!(output, "{footer}")?;
    }

    output.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::writers::Output;
    use rsql_drivers::{LimitQueryResult, MemoryQueryResult, QueryResultExt, Value};
    use std::time::Duration;

    fn query_result(rows: u8) -> Results<'static> {
        let rows = vec![vec![Value::Null, Value::I64(12345)]; usize::from(rows)];
        let query_result =
            MemoryQueryResult::new(vec!["id".to_string(), "value".to_string()], rows);
        Query(Box::pin(query_result))
    }

    fn test_write_footer(
        options: &mut FormatterOptions,
        results: &Results<'_>,
        query_rows: u64,
    ) -> Result<String> {
        let output = &mut Output::default();
        options.elapsed = Duration::from_nanos(9);

        write_footer(options, results, query_rows, output)?;

        let output = output.to_string().replace("\r\n", "\n");
        Ok(output)
    }

    #[test]
    fn test_write_footer_disabled() -> Result<()> {
        let mut options = FormatterOptions {
            footer: false,
            ..Default::default()
        };
        let output = test_write_footer(&mut options, &query_result(0), 0)?;
        assert!(!output.contains("row"));
        Ok(())
    }

    #[test]
    fn test_write_footer_disabled_flushes_output() -> Result<()> {
        use crate::writers::Writer;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct FlushCounterWriter {
            flushes: Arc<AtomicUsize>,
        }

        impl Write for FlushCounterWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.flushes.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        impl std::fmt::Display for FlushCounterWriter {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "flush-counter")
            }
        }

        impl Writer for FlushCounterWriter {}

        let flushes = Arc::new(AtomicUsize::new(0));
        let mut output = Output::new(Box::new(FlushCounterWriter {
            flushes: Arc::clone(&flushes),
        }));
        let options = FormatterOptions {
            footer: false,
            ..Default::default()
        };
        write_footer(&options, &query_result(0), 0, &mut output)?;
        assert_eq!(flushes.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn test_write_footer_execute() -> Result<()> {
        let mut options = FormatterOptions::default();
        let output = test_write_footer(&mut options, &Execute(42), 0)?;
        assert!(output.contains("42 rows"));
        assert!(output.contains("(9ns)"));
        Ok(())
    }

    #[test]
    fn test_write_footer_execute_no_changes() -> Result<()> {
        let mut options = FormatterOptions {
            changes: false,
            rows: true,
            ..Default::default()
        };
        let output = test_write_footer(&mut options, &Execute(42), 0)?;
        assert!(!output.contains("42 rows"));
        assert!(output.contains("(9ns)"));
        Ok(())
    }

    #[test]
    fn test_write_footer_no_rows() -> Result<()> {
        let mut options = FormatterOptions::default();
        let output = test_write_footer(&mut options, &query_result(0), 0)?;
        assert!(output.contains("0 rows"));
        assert!(output.contains("(9ns)"));
        Ok(())
    }

    #[test]
    fn test_write_footer_one_row() -> Result<()> {
        let mut options = FormatterOptions {
            changes: false,
            ..Default::default()
        };
        let output = test_write_footer(&mut options, &query_result(1), 1)?;
        assert!(output.contains("1 row"));
        assert!(output.contains("(9ns)"));
        Ok(())
    }

    #[test]
    fn test_write_footer_one_row_no_rows_displayed() -> Result<()> {
        let mut options = FormatterOptions {
            changes: true,
            rows: false,
            ..Default::default()
        };
        let output = test_write_footer(&mut options, &query_result(1), 1)?;
        assert!(!output.contains("1 row"));
        assert!(output.contains("(9ns)"));
        Ok(())
    }

    #[test]
    fn test_write_footer_no_color_and_no_timer() -> Result<()> {
        let mut options = FormatterOptions {
            color: false,
            timer: false,
            ..Default::default()
        };
        let output = test_write_footer(&mut options, &query_result(1), 1)?;
        assert!(output.contains("1 row"));
        assert!(!output.contains("(9ns)"));
        Ok(())
    }

    #[tokio::test]
    async fn test_write_footer_truncated() -> Result<()> {
        let mut options = FormatterOptions {
            color: false,
            timer: false,
            ..Default::default()
        };
        let inner = MemoryQueryResult::new(
            vec!["id".to_string()],
            vec![vec![Value::I64(1)], vec![Value::I64(2)]],
        );
        let mut limited = LimitQueryResult::new(inner, 1);
        while limited.next().await?.is_some() {}
        let results = Query(Box::pin(limited));
        let output = test_write_footer(&mut options, &results, 1)?;
        assert!(output.contains("1 row (truncated)"));
        Ok(())
    }

    #[test]
    fn test_write_footer_color_respects_output_supports_color_and_timer() -> Result<()> {
        use crate::writers::Writer;

        #[derive(Debug, Default)]
        struct ColorCapableWriter {
            buf: Vec<u8>,
            color: bool,
        }
        impl Write for ColorCapableWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.buf.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl std::fmt::Display for ColorCapableWriter {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&String::from_utf8_lossy(&self.buf))
            }
        }
        impl Writer for ColorCapableWriter {
            fn supports_color(&self) -> bool {
                self.color
            }
        }

        // Non-color sink must NEVER receive ANSI escapes even when options.color == true
        let mut plain_out = Output::new(Box::new(ColorCapableWriter {
            buf: Vec::new(),
            color: false,
        }));
        let opts_color_timer = FormatterOptions {
            color: true,
            timer: true,
            elapsed: Duration::from_nanos(9),
            ..Default::default()
        };
        write_footer(&opts_color_timer, &query_result(1), 1, &mut plain_out)?;
        assert_eq!(plain_out.to_string().replace("\r\n", "\n"), "1 row (9ns)\n");

        // Color-capable sink receives dimmed elapsed when timer == true
        let mut ansi_out = Output::new(Box::new(ColorCapableWriter {
            buf: Vec::new(),
            color: true,
        }));
        write_footer(&opts_color_timer, &query_result(1), 1, &mut ansi_out)?;
        assert_eq!(
            ansi_out.to_string().replace("\r\n", "\n"),
            "1 row \x1b[2m(9ns)\x1b[0m\n"
        );

        // Color-capable sink with timer == false must NOT emit empty ANSI escapes
        let mut no_timer_out = Output::new(Box::new(ColorCapableWriter {
            buf: Vec::new(),
            color: true,
        }));
        let opts_no_timer = FormatterOptions {
            color: true,
            timer: false,
            ..Default::default()
        };
        write_footer(&opts_no_timer, &query_result(1), 1, &mut no_timer_out)?;
        assert_eq!(no_timer_out.to_string().replace("\r\n", "\n"), "1 row\n");

        // Both rows and timer disabled produces empty output (no blank or escape-only line)
        let mut empty_out = Output::new(Box::new(ColorCapableWriter {
            buf: Vec::new(),
            color: true,
        }));
        let opts_neither = FormatterOptions {
            color: true,
            rows: false,
            timer: false,
            ..Default::default()
        };
        write_footer(&opts_neither, &query_result(1), 1, &mut empty_out)?;
        assert_eq!(empty_out.to_string(), "");
        Ok(())
    }
}
