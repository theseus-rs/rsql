//! Benchmarks for production `rsql_formatters` (`json`, `jsonl`, `columnar`, `csv`, `ascii`).

#![expect(
    clippy::expect_used,
    reason = "criterion benchmarks expect deterministic fixture setup"
)]

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use rsql_drivers::{
    ColumnChunk, ColumnInfo, DataType, QueryResult, Result, ResultSchema, Row,
    SingleChunkQueryResult, TypedQueryResult, ValueRef,
};
use rsql_formatters::writers::Output;
use rsql_formatters::{FormatterManager, FormatterOptions, Results};
use std::fmt::Write as _;
use std::hint::black_box;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::runtime::Runtime;

const ROWS_10K: usize = 10_000;
const ROWS_1K: usize = 1_000;
const PAYLOAD_PAD: &str = "lorem_ipsum_dolor_sit_amet_consectetur_adipiscing_elit_sed_do_eiusmod_tempor_incididunt_ut_labore_et_dolore_magna_aliqua";

#[derive(Debug)]
struct RawJsonRow {
    schema: Arc<ResultSchema>,
    id: i64,
    payload: String,
}

impl Row for RawJsonRow {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        match index {
            0 => Ok(ValueRef::I64(self.id)),
            1 => Ok(ValueRef::Json(&self.payload)),
            _ => Ok(ValueRef::Null),
        }
    }
}

#[derive(Debug)]
struct RawJsonQueryResult {
    schema: Arc<ResultSchema>,
    rows: Vec<String>,
    cursor: usize,
    active: Option<RawJsonRow>,
}

impl QueryResult for RawJsonQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Result<bool>> {
        if self.cursor >= self.rows.len() {
            self.active = None;
            return Poll::Ready(Ok(false));
        }
        let id = i64::try_from(self.cursor + 1).unwrap_or(0);
        let payload = self.rows.get(self.cursor).cloned().unwrap_or_default();
        self.cursor += 1;
        self.active = Some(RawJsonRow {
            schema: Arc::clone(&self.schema),
            id,
            payload,
        });
        Poll::Ready(Ok(true))
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.active.as_ref().map(|r| r as &dyn Row)
    }
}

impl TypedQueryResult for RawJsonQueryResult {
    type Row<'r>
        = RawJsonRow
    where
        Self: 'r;

    fn current_typed_row(&self) -> Option<&Self::Row<'_>> {
        self.active.as_ref()
    }
}

fn build_schema() -> Arc<ResultSchema> {
    ResultSchema::new(vec![
        ColumnInfo::with_type("id", DataType::I64, "INTEGER", Some(false)),
        ColumnInfo::with_type("category", DataType::I64, "INTEGER", Some(false)),
        ColumnInfo::with_type("score", DataType::F64, "REAL", Some(false)),
        ColumnInfo::with_type("active", DataType::Bool, "BOOLEAN", Some(false)),
        ColumnInfo::with_type("code", DataType::Str, "TEXT", Some(false)),
        ColumnInfo::with_type("payload", DataType::Str, "TEXT", Some(false)),
        ColumnInfo::with_type("note", DataType::Str, "TEXT", Some(true)),
        ColumnInfo::with_type("amount", DataType::I64, "INTEGER", Some(false)),
    ])
}

fn build_chunk(schema: &Arc<ResultSchema>, count: usize) -> ColumnChunk {
    let mut chunk = ColumnChunk::with_capacity(Arc::clone(schema), count);
    let mut code = String::with_capacity(16);
    let mut payload = String::with_capacity(160);
    let mut note = String::with_capacity(16);
    for idx in 0..count {
        let ordinal = idx + 1;
        let id = i64::try_from(ordinal).unwrap_or(0);
        let category = i64::try_from(ordinal % 100).unwrap_or(0);
        #[expect(clippy::cast_precision_loss, reason = "synthetic benchmark score")]
        let score = (id as f64) * 0.12345;
        let active = ordinal.is_multiple_of(2);
        code.clear();
        write!(&mut code, "CODE-{id:06}").expect("code");
        payload.clear();
        write!(&mut payload, "row-{id:06}-{PAYLOAD_PAD}").expect("payload");
        chunk.push_cell(0, ValueRef::I64(id));
        chunk.push_cell(1, ValueRef::I64(category));
        chunk.push_cell(2, ValueRef::F64(score));
        chunk.push_cell(3, ValueRef::Bool(active));
        chunk.push_cell(4, ValueRef::Str(&code));
        chunk.push_cell(5, ValueRef::Str(&payload));
        if active {
            note.clear();
            write!(&mut note, "note-{id}").expect("note");
            chunk.push_cell(6, ValueRef::Str(&note));
        } else {
            chunk.push_cell(6, ValueRef::Null);
        }
        chunk.push_cell(7, ValueRef::I64(id * 17));
        chunk.finish_row();
    }
    chunk
}

fn bench_table_formatter(
    criterion: &mut Criterion,
    runtime: &Runtime,
    schema: &Arc<ResultSchema>,
    manager: &FormatterManager,
    options: &FormatterOptions,
) {
    if let Some(ascii) = manager.get("ascii") {
        let mut table_group = criterion.benchmark_group("formatters_1k_table");
        table_group.throughput(Throughput::Elements(ROWS_1K as u64));
        table_group.bench_function("ascii", |b| {
            b.iter_batched(
                || build_chunk(schema, ROWS_1K),
                |chunk| {
                    let mut results = Results::Query(Box::pin(SingleChunkQueryResult::new(chunk)));
                    let mut output = Output::default();
                    runtime
                        .block_on(ascii.format(options, &mut results, &mut output))
                        .expect("format");
                    (black_box(output), results)
                },
                criterion::BatchSize::LargeInput,
            );
        });
        table_group.finish();
    }
}

fn bench_streaming_formatters(
    criterion: &mut Criterion,
    runtime: &Runtime,
    schema: &Arc<ResultSchema>,
    manager: &FormatterManager,
    options: &FormatterOptions,
) {
    let mut stream_group = criterion.benchmark_group("formatters_10k_8cols");
    stream_group.throughput(Throughput::Elements(ROWS_10K as u64));

    for fmt_name in ["jsonl", "json", "columnar", "csv"] {
        let Some(formatter) = manager.get(fmt_name) else {
            continue;
        };
        stream_group.bench_function(fmt_name, |b| {
            b.iter_batched(
                || build_chunk(schema, ROWS_10K),
                |chunk| {
                    let mut results = Results::Query(Box::pin(SingleChunkQueryResult::new(chunk)));
                    let mut output = Output::default();
                    runtime
                        .block_on(formatter.format(options, &mut results, &mut output))
                        .expect("format");
                    (black_box(output), results)
                },
                criterion::BatchSize::LargeInput,
            );
        });
    }

    if let Some(jsonl) = manager.get("jsonl") {
        let json_schema = ResultSchema::from_names(["id", "doc"]);
        let raw_docs: Vec<String> = (0..ROWS_10K)
            .map(|i| {
                format!(r#"{{"id":{i},"user":"alice_{i}","tags":["alpha","beta"],"score":99.5}}"#)
            })
            .collect();
        stream_group.bench_function("jsonl_raw_json_passthrough", |b| {
            b.iter_batched(
                || RawJsonQueryResult {
                    schema: Arc::clone(&json_schema),
                    rows: raw_docs.clone(),
                    cursor: 0,
                    active: None,
                },
                |qr| {
                    let mut results = Results::Query(Box::pin(qr));
                    let mut output = Output::default();
                    runtime
                        .block_on(jsonl.format(options, &mut results, &mut output))
                        .expect("format");
                    (black_box(output), results)
                },
                criterion::BatchSize::LargeInput,
            );
        });
    }
    stream_group.finish();
}

fn bench_formatters(criterion: &mut Criterion) {
    let runtime = Runtime::new().expect("rt");
    let schema = build_schema();
    let manager = FormatterManager::default();
    let options = FormatterOptions {
        color: false,
        footer: false,
        timer: false,
        ..Default::default()
    };

    bench_streaming_formatters(criterion, &runtime, &schema, &manager, &options);
    bench_table_formatter(criterion, &runtime, &schema, &manager, &options);
}

criterion_group!(
    name = benches;
    config = Criterion::default()
        .sample_size(10)
        .measurement_time(Duration::from_secs(2));
    targets = bench_formatters
);
criterion_main!(benches);
