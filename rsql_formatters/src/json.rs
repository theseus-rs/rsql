use crate::Results::{Execute, Query};
use crate::error::Result;
use crate::footer::write_footer;
use crate::formatter::FormatterOptions;
use crate::json_writer::{
    JSON_BUF_CAPACITY, maybe_flush, precompute_key_prefixes, write_json_column_cell,
    write_json_value_ref,
};
use crate::writers::Output;
use crate::{Highlighter, Results};
#[cfg(feature = "json")]
use async_trait::async_trait;
use rsql_drivers::{BoxQueryResult, ColumnData, QueryResultExt, ResultSchema};
use serde_json::json;
use std::io::Write;

/// A formatter for JSON.
#[cfg(feature = "json")]
#[derive(Debug, Default)]
pub struct Formatter;

#[cfg(feature = "json")]
#[async_trait]
impl crate::Formatter for Formatter {
    fn identifier(&self) -> &'static str {
        "json"
    }

    async fn format<'a>(
        &self,
        options: &FormatterOptions,
        results: &mut Results<'a>,
        output: &mut Output,
    ) -> Result<()> {
        format_json(options, false, results, output).await
    }
}

pub(crate) async fn format_json(
    options: &FormatterOptions,
    jsonl: bool,
    results: &mut Results<'_>,
    output: &mut Output,
) -> Result<()> {
    let highlighter = Highlighter::for_output(options, "json", output);
    let query_result = match results {
        Query(query_result) => query_result,
        Execute(rows_affected) => {
            if options.footer {
                return write_footer(options, results, 0, output);
            }
            let payload = json!({ "rows_affected": rows_affected }).to_string();
            writeln!(output, "{}", highlighter.highlight(payload.as_str())?)?;
            output.flush()?;
            return Ok(());
        }
    };

    let schema = std::sync::Arc::clone(query_result.schema());
    let highlight = highlighter.is_active();

    if jsonl {
        let rows = if highlight {
            write_jsonl_highlighted(
                output,
                &highlighter,
                query_result,
                &schema,
                options.max_cell_bytes,
            )
            .await?
        } else {
            write_jsonl_buffered(output, query_result, &schema, options.max_cell_bytes).await?
        };
        return write_footer(options, results, rows, output);
    }

    // Pretty-printed JSON array streamed single-pass through a 64 KiB buffer with pre-escaped keys.
    let rows = if highlight {
        let mut buf = Vec::with_capacity(4096);
        let rows = write_pretty_json_array(&mut buf, query_result, &schema, options.max_cell_bytes)
            .await?;
        let text = String::from_utf8(buf)?;
        write!(output, "{}", highlighter.highlight(text.as_str())?)?;
        rows
    } else {
        write_pretty_json_array(output, query_result, &schema, options.max_cell_bytes).await?
    };

    writeln!(output)?;
    write_footer(options, results, rows, output)
}

async fn write_jsonl_buffered<W: Write>(
    writer: &mut W,
    query_result: &mut BoxQueryResult<'_>,
    schema: &ResultSchema,
    max_cell_bytes: usize,
) -> Result<u64> {
    let key_prefixes = precompute_key_prefixes(schema.column_names(), false);
    let num_cols = key_prefixes.len();
    let mut buf = Vec::with_capacity(JSON_BUF_CAPACITY);
    let mut rows: u64 = 0;
    let mut used_batches = false;

    while let Some(batch) = query_result.next_batch().await? {
        used_batches = true;
        let mut cols: Vec<ColumnData<'_>> = Vec::with_capacity(num_cols);
        for c in 0..num_cols {
            cols.push(batch.column(c)?);
        }
        let num_rows = batch.num_rows();
        for r in 0..num_rows {
            if rows > 0 {
                buf.push(b'\n');
            }
            buf.push(b'{');
            for (col, prefix) in cols.iter().zip(&key_prefixes) {
                buf.extend_from_slice(prefix);
                write_json_column_cell(&mut buf, col, r, max_cell_bytes, None)?;
            }
            buf.push(b'}');
            rows += 1;
            maybe_flush(&mut buf, writer)?;
        }
    }

    if !used_batches {
        while let Some(row) = query_result.next().await? {
            if rows > 0 {
                buf.push(b'\n');
            }
            buf.push(b'{');
            for (idx, prefix) in key_prefixes.iter().enumerate() {
                buf.extend_from_slice(prefix);
                let val = row.get_ref(idx)?;
                write_json_value_ref(&mut buf, val, max_cell_bytes, None)?;
            }
            buf.push(b'}');
            rows += 1;
            maybe_flush(&mut buf, writer)?;
        }
    }

    if rows > 0 {
        buf.push(b'\n');
    }
    writer.write_all(&buf)?;
    Ok(rows)
}

async fn write_jsonl_highlighted(
    output: &mut Output,
    highlighter: &Highlighter,
    query_result: &mut BoxQueryResult<'_>,
    schema: &ResultSchema,
    max_cell_bytes: usize,
) -> Result<u64> {
    let key_prefixes = precompute_key_prefixes(schema.column_names(), false);
    let mut line_buf = Vec::with_capacity(256);
    let mut rows: u64 = 0;

    while let Some(row) = query_result.next().await? {
        if rows > 0 {
            writeln!(output)?;
        }
        line_buf.clear();
        line_buf.push(b'{');
        for (idx, prefix) in key_prefixes.iter().enumerate() {
            line_buf.extend_from_slice(prefix);
            let val = row.get_ref(idx)?;
            write_json_value_ref(&mut line_buf, val, max_cell_bytes, None)?;
        }
        line_buf.push(b'}');
        let text =
            std::str::from_utf8(&line_buf).map_err(|e| crate::Error::IoError(e.to_string()))?;
        write!(output, "{}", highlighter.highlight(text)?)?;
        rows += 1;
    }

    if rows > 0 {
        writeln!(output)?;
    }
    Ok(rows)
}

async fn write_pretty_json_array<W: Write>(
    writer: &mut W,
    query_result: &mut BoxQueryResult<'_>,
    schema: &ResultSchema,
    max_cell_bytes: usize,
) -> Result<u64> {
    let key_prefixes = precompute_key_prefixes(schema.column_names(), true);
    let num_cols = key_prefixes.len();
    let mut buf = Vec::with_capacity(JSON_BUF_CAPACITY);
    let mut rows: u64 = 0;
    let mut used_batches = false;

    while let Some(batch) = query_result.next_batch().await? {
        used_batches = true;
        let mut cols: Vec<ColumnData<'_>> = Vec::with_capacity(num_cols);
        for c in 0..num_cols {
            cols.push(batch.column(c)?);
        }
        let num_rows = batch.num_rows();
        for r in 0..num_rows {
            if rows == 0 {
                buf.extend_from_slice(b"[\n");
            } else {
                buf.extend_from_slice(b",\n");
            }
            if num_cols == 0 {
                buf.extend_from_slice(b"  {}");
            } else {
                buf.extend_from_slice(b"  {\n");
                for (col, prefix) in cols.iter().zip(&key_prefixes) {
                    buf.extend_from_slice(prefix);
                    write_json_column_cell(&mut buf, col, r, max_cell_bytes, Some(b"    "))?;
                }
                buf.extend_from_slice(b"\n  }");
            }
            rows += 1;
            maybe_flush(&mut buf, writer)?;
        }
    }

    if !used_batches {
        while let Some(row) = query_result.next().await? {
            if rows == 0 {
                buf.extend_from_slice(b"[\n");
            } else {
                buf.extend_from_slice(b",\n");
            }
            if num_cols == 0 {
                buf.extend_from_slice(b"  {}");
            } else {
                buf.extend_from_slice(b"  {\n");
                for (idx, prefix) in key_prefixes.iter().enumerate() {
                    buf.extend_from_slice(prefix);
                    let val = row.get_ref(idx)?;
                    write_json_value_ref(&mut buf, val, max_cell_bytes, Some(b"    "))?;
                }
                buf.extend_from_slice(b"\n  }");
            }
            rows += 1;
            maybe_flush(&mut buf, writer)?;
        }
    }

    if rows == 0 {
        buf.extend_from_slice(b"[]");
    } else {
        buf.extend_from_slice(b"\n]");
    }
    writer.write_all(&buf)?;
    Ok(rows)
}

#[cfg(all(test, feature = "json"))]
mod test {
    use super::*;
    use crate::Formatter;
    use crate::Results::{Execute, Query};
    use crate::formatter::FormatterOptions;
    use crate::writers::Output;
    use indoc::indoc;
    use rsql_drivers::{
        ColumnChunk, MemoryQueryResult, ResultSchema, SingleChunkQueryResult, Value, ValueRef,
    };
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
    async fn test_format_query_column_batch_path() -> Result<()> {
        let schema = ResultSchema::from_names(["id", "label"]);
        let mut chunk = ColumnChunk::with_capacity(schema, 2);
        chunk.push_cell(0, ValueRef::I64(1));
        chunk.push_cell(1, ValueRef::Str("a\"b\nc"));
        chunk.finish_row();
        chunk.push_cell(0, ValueRef::I64(2));
        chunk.push_cell(1, ValueRef::Null);
        chunk.finish_row();

        let options = FormatterOptions {
            color: false,
            footer: false,
            ..Default::default()
        };
        let mut results = Query(Box::pin(SingleChunkQueryResult::new(chunk)));
        let output = &mut Output::default();
        Formatter.format(&options, &mut results, output).await?;

        let parsed: serde_json::Value = serde_json::from_str(&output.to_string())?;
        assert_eq!(
            parsed,
            json!([{"id": 1, "label": "a\"b\nc"}, {"id": 2, "label": null}])
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_format_execute_without_footer() -> Result<()> {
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
    async fn test_format_query_max_cell_bytes() -> Result<()> {
        let options = FormatterOptions {
            color: false,
            footer: false,
            max_cell_bytes: 5,
            ..Default::default()
        };
        let mut query_result = Query(Box::pin(MemoryQueryResult::new(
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

    #[cfg(feature = "jsonl")]
    #[tokio::test]
    async fn test_jsonl_multiline_malformed_and_empty() -> Result<()> {
        use crate::jsonl;
        use rsql_drivers::{QueryResult, Result as DriverResult, Row, ValueRef};
        use std::pin::Pin;
        use std::sync::Arc;
        use std::task::{Context, Poll};

        #[derive(Debug)]
        struct JsonRefRow {
            schema: Arc<ResultSchema>,
            cells: Vec<String>,
        }
        impl Row for JsonRefRow {
            fn schema(&self) -> &ResultSchema {
                &self.schema
            }
            fn len(&self) -> usize {
                self.cells.len()
            }
            fn get_ref(&self, index: usize) -> DriverResult<ValueRef<'_>> {
                Ok(ValueRef::Json(
                    self.cells.get(index).map_or("", String::as_str),
                ))
            }
        }
        #[derive(Debug)]
        struct JsonRowsResult {
            schema: Arc<ResultSchema>,
            rows: Vec<JsonRefRow>,
            current: Option<JsonRefRow>,
        }
        impl QueryResult for JsonRowsResult {
            fn schema(&self) -> &Arc<ResultSchema> {
                &self.schema
            }
            fn poll_advance(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<DriverResult<bool>> {
                let this = self.get_mut();
                if this.rows.is_empty() {
                    this.current = None;
                    Poll::Ready(Ok(false))
                } else {
                    this.current = Some(this.rows.remove(0));
                    Poll::Ready(Ok(true))
                }
            }
            fn current_row(&self) -> Option<&dyn Row> {
                self.current.as_ref().map(|r| r as &dyn Row)
            }
        }

        let schema = ResultSchema::from_names(["good", "bad"]);
        let row = JsonRefRow {
            schema: Arc::clone(&schema),
            cells: vec![
                "{\n  \"a\": 1,\n  \"b\": [2, 3]\n}".to_string(),
                "123abc".to_string(),
            ],
        };
        assert_eq!(row.len(), row.schema().len());
        let mut results = Query(Box::pin(JsonRowsResult {
            schema: Arc::clone(&schema),
            rows: vec![row],
            current: None,
        }));
        let options = FormatterOptions {
            color: false,
            footer: false,
            ..Default::default()
        };
        let output = &mut Output::default();
        jsonl::Formatter
            .format(&options, &mut results, output)
            .await?;
        let text = output.to_string();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "JSONL must stay single-line: {text:?}");
        let parsed: serde_json::Value = serde_json::from_str(lines.first().copied().unwrap_or(""))?;
        assert_eq!(
            parsed,
            json!({"good": {"a": 1, "b": [2, 3]}, "bad": "123abc"})
        );

        // 0-row JSONL without footer emits empty output (no spurious blank line)
        let mut empty_results = Query(Box::pin(MemoryQueryResult::new(vec!["id".into()], vec![])));
        let empty_out = &mut Output::default();
        jsonl::Formatter
            .format(&options, &mut empty_results, empty_out)
            .await?;
        assert_eq!(empty_out.to_string(), "");
        Ok(())
    }

    #[tokio::test]
    async fn test_json_short_batch_returns_error() -> Result<()> {
        use rsql_drivers::{ColumnBatch, ColumnData, QueryResult, Result as DriverResult, Row};
        use std::pin::Pin;
        use std::sync::Arc;
        use std::task::{Context, Poll};

        #[derive(Debug)]
        struct ShortBatch {
            schema: Arc<ResultSchema>,
        }
        impl ColumnBatch for ShortBatch {
            fn schema(&self) -> &Arc<ResultSchema> {
                &self.schema
            }
            fn num_rows(&self) -> usize {
                3
            }
            fn column(&self, _index: usize) -> DriverResult<ColumnData<'_>> {
                Ok(ColumnData::I64 {
                    values: &[1],
                    nulls: None,
                })
            }
        }
        #[derive(Debug)]
        struct ShortBatchResult {
            schema: Arc<ResultSchema>,
            batch: Option<ShortBatch>,
            yielded: bool,
        }
        impl QueryResult for ShortBatchResult {
            fn schema(&self) -> &Arc<ResultSchema> {
                &self.schema
            }
            fn poll_advance(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<DriverResult<bool>> {
                Poll::Ready(Ok(false))
            }
            fn current_row(&self) -> Option<&dyn Row> {
                None
            }
            fn poll_advance_batch(
                self: Pin<&mut Self>,
                _cx: &mut Context<'_>,
            ) -> Poll<DriverResult<bool>> {
                let this = self.get_mut();
                if this.yielded {
                    this.batch = None;
                    Poll::Ready(Ok(false))
                } else {
                    this.yielded = true;
                    Poll::Ready(Ok(true))
                }
            }
            fn current_batch(&self) -> Option<&dyn ColumnBatch> {
                if self.yielded {
                    self.batch.as_ref().map(|b| b as &dyn ColumnBatch)
                } else {
                    None
                }
            }
        }
        let options = FormatterOptions {
            color: false,
            footer: false,
            ..Default::default()
        };
        let s_schema = ResultSchema::from_names(["id"]);
        let mut short_res = Query(Box::pin(ShortBatchResult {
            schema: Arc::clone(&s_schema),
            batch: Some(ShortBatch { schema: s_schema }),
            yielded: false,
        }));
        assert!(matches!(&short_res, Query(result) if result.current_batch().is_none()));
        let err_out = &mut Output::default();
        assert!(
            Formatter
                .format(&options, &mut short_res, err_out)
                .await
                .is_err()
        );
        if let Query(result) = &mut short_res {
            assert!(
                result
                    .current_batch()
                    .is_some_and(|batch| Arc::ptr_eq(batch.schema(), result.schema()))
            );
            assert!(result.next_batch().await?.is_none());
            assert!(result.current_batch().is_none());
            assert!(result.next().await?.is_none());
            assert!(result.current_row().is_none());
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_format_json_and_jsonl_color_empty_batch_and_zero_cols() -> Result<()> {
        // 1. Highlighted pretty JSON array
        let color_opts = FormatterOptions {
            color: true,
            footer: false,
            ..Default::default()
        };
        let mut qr_color = Query(Box::pin(MemoryQueryResult::new(
            vec!["id".to_string()],
            vec![vec![Value::I64(1)]],
        )));
        let out_color = &mut Output::default();
        format_json(&color_opts, false, &mut qr_color, out_color).await?;
        assert!(out_color.to_string().contains("id"));

        // 2. Highlighted JSONL (via format_json + direct write_jsonl_highlighted for non-TTY CI)
        let mut qr_jsonl_color = Query(Box::pin(MemoryQueryResult::new(
            vec!["id".to_string(), "name".to_string()],
            vec![
                vec![Value::I64(1), Value::String("a".to_string())],
                vec![Value::I64(2), Value::String("b".to_string())],
            ],
        )));
        let out_jsonl_color = &mut Output::default();
        format_json(&color_opts, true, &mut qr_jsonl_color, out_jsonl_color).await?;
        assert_eq!(out_jsonl_color.to_string().lines().count(), 2);

        let highlighter = Highlighter::new(&color_opts, "json");
        let mut direct_qr: BoxQueryResult<'_> = Box::pin(MemoryQueryResult::new(
            vec!["id".to_string(), "name".to_string()],
            vec![
                vec![Value::I64(1), Value::String("a".to_string())],
                vec![Value::I64(2), Value::String("b".to_string())],
            ],
        ));
        let direct_schema = std::sync::Arc::clone(direct_qr.schema());
        let out_direct = &mut Output::default();
        let direct_rows =
            write_jsonl_highlighted(out_direct, &highlighter, &mut direct_qr, &direct_schema, 0)
                .await?;
        assert_eq!(direct_rows, 2);
        assert_eq!(out_direct.to_string().lines().count(), 2);

        let mut direct_empty_qr: BoxQueryResult<'_> =
            Box::pin(MemoryQueryResult::new(vec!["id".to_string()], vec![]));
        let empty_schema = std::sync::Arc::clone(direct_empty_qr.schema());
        let out_direct_empty = &mut Output::default();
        let empty_rows = write_jsonl_highlighted(
            out_direct_empty,
            &highlighter,
            &mut direct_empty_qr,
            &empty_schema,
            0,
        )
        .await?;
        assert_eq!(empty_rows, 0);
        assert_eq!(out_direct_empty.to_string(), "");

        let mut qr_jsonl_empty = Query(Box::pin(MemoryQueryResult::new(
            vec!["id".to_string()],
            vec![],
        )));
        let out_jsonl_empty = &mut Output::default();
        format_json(&color_opts, true, &mut qr_jsonl_empty, out_jsonl_empty).await?;
        assert_eq!(out_jsonl_empty.to_string(), "");

        // 3. Buffered JSONL batch path (multi-row SingleChunkQueryResult)
        let plain_opts = FormatterOptions {
            color: false,
            footer: false,
            ..Default::default()
        };
        let schema = ResultSchema::from_names(["id", "v"]);
        let mut chunk = ColumnChunk::with_capacity(schema, 2);
        chunk.push_cell(0, ValueRef::I64(1));
        chunk.push_cell(1, ValueRef::Str("x"));
        chunk.finish_row();
        chunk.push_cell(0, ValueRef::I64(2));
        chunk.push_cell(1, ValueRef::Null);
        chunk.finish_row();
        let mut batch_jsonl = Query(Box::pin(SingleChunkQueryResult::new(chunk)));
        let out_batch_jsonl = &mut Output::default();
        format_json(&plain_opts, true, &mut batch_jsonl, out_batch_jsonl).await?;
        assert_eq!(
            out_batch_jsonl.to_string(),
            "{\"id\":1,\"v\":\"x\"}\n{\"id\":2,\"v\":null}\n"
        );

        // 4. Pretty JSON array with 0 columns (both batch and row-only paths) and 0 rows
        let mut zero_col_chunk = ColumnChunk::with_capacity(ResultSchema::empty(), 2);
        zero_col_chunk.finish_row();
        zero_col_chunk.finish_row();
        let mut batch_zero_cols = Query(Box::pin(SingleChunkQueryResult::new(zero_col_chunk)));
        let out_zero_batch = &mut Output::default();
        format_json(&plain_opts, false, &mut batch_zero_cols, out_zero_batch).await?;
        assert_eq!(out_zero_batch.to_string().trim(), "[\n  {},\n  {}\n]");

        let mut row_zero_cols = Query(Box::pin(MemoryQueryResult::new(vec![], vec![vec![]])));
        let out_zero_row = &mut Output::default();
        format_json(&plain_opts, false, &mut row_zero_cols, out_zero_row).await?;
        assert_eq!(out_zero_row.to_string().trim(), "[\n  {}\n]");

        let mut empty_pretty = Query(Box::pin(MemoryQueryResult::new(
            vec!["id".to_string()],
            vec![],
        )));
        let out_empty_pretty = &mut Output::default();
        format_json(&plain_opts, false, &mut empty_pretty, out_empty_pretty).await?;
        assert_eq!(out_empty_pretty.to_string().trim(), "[]");
        Ok(())
    }
}
