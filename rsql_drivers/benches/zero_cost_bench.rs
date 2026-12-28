//! Comprehensive zero-cost evaluation benchmarks comparing:
//! 1. Raw native drivers (`rusqlite`, `sqlx::sqlite`) vs `rsql` typed & dyn drivers
//! 2. `Row` / `FromRow` / `ValueRef` / `ToSql` / `Params` / `ColumnChunk` microbenchmarks
//! 3. Dynamic formatter/serde throughput (`write_display`, `serde_json`)

#![expect(
    clippy::expect_used,
    reason = "criterion benchmarks expect deterministic fixture setup"
)]
#![expect(
    clippy::print_stdout,
    reason = "benchmarks print type layout diagnostics once"
)]

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use futures_util::TryStreamExt;
use rsql_driver::{
    ColumnChunk, ColumnData, ColumnInfo, DataType, Error, FromBatch, FromRow, LimitQueryResult,
    MemoryQueryResult, OwnedRow, ParamRefs, Params, Result, ResultSchema, Row, RowExt,
    SingleChunkQueryResult, ToSql, Value, ValueRef, collect_params,
};
#[cfg(any(feature = "driver-rusqlite", feature = "driver-sqlite"))]
use rsql_driver::{Connection, DynConnection, QueryResultExt, TypedConnection, TypedDriver};
#[cfg(feature = "driver-rusqlite")]
use rsql_driver::{ConnectionExt, TypedConnectionExt};
use serde::ser::SerializeSeq;
use serde::{Serialize, Serializer};
use sqlx::{Connection as SqlxConnection, Row as SqlxRow};
use std::fmt::Write as _;
use std::hint::black_box;
use std::path::Path;
use std::sync::{Arc, Once};
use std::time::Duration;
use tokio::runtime::Runtime;

const MEDIUM_ROWS: usize = 10_000;
const LARGE_ROWS: usize = 100_000;
const OLTP_QUERIES: i64 = 1_000;
const SQLX_OLTP_QUERIES: i64 = 200;
const PAYLOAD_PAD: &str = "lorem_ipsum_dolor_sit_amet_consectetur_adipiscing_elit_sed_do_eiusmod_tempor_incididunt_ut_labore_et_dolore_magna_aliqua";
const SCAN_SQL: &str = "SELECT id, category, score, active, code, payload, note, amount FROM bench";
const POINT_SQL: &str =
    "SELECT id, category, score, active, code, payload, note, amount FROM bench WHERE id = ?";

#[derive(Debug, FromRow, FromBatch)]
struct TwoColRow<'a> {
    #[rsql(column = 0)]
    id: i64,
    #[rsql(column = 5)]
    payload: &'a str,
}

#[derive(Debug, FromRow, FromBatch)]
struct FullRow<'a> {
    #[rsql(column = 0)]
    id: i64,
    #[rsql(column = 1)]
    category: i64,
    #[rsql(column = 2)]
    score: f64,
    #[rsql(column = 3)]
    active: i64,
    #[rsql(column = 4)]
    code: &'a str,
    #[rsql(column = 5)]
    payload: &'a str,
    #[rsql(column = 6)]
    note: Option<&'a str>,
    #[rsql(column = 7)]
    amount: i64,
}

struct RowSeq<'a>(&'a dyn Row);

impl Serialize for RowSeq<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> core::result::Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for idx in 0..self.0.len() {
            let val = self.0.get_ref(idx).map_err(serde::ser::Error::custom)?;
            seq.serialize_element(&val)?;
        }
        seq.end()
    }
}

#[inline]
fn fold_full_row(row: &FullRow<'_>) -> u64 {
    let mut acc = 0u64;
    acc = acc.wrapping_add(row.id.cast_unsigned());
    acc = acc.wrapping_add(row.category.cast_unsigned());
    acc = acc.wrapping_add(row.score.to_bits());
    acc = acc.wrapping_add(row.active.cast_unsigned());
    acc = acc.wrapping_add(row.code.len() as u64);
    acc = acc.wrapping_add(row.payload.len() as u64);
    acc = acc.wrapping_add(row.note.map_or(0, str::len) as u64);
    acc = acc.wrapping_add(row.amount.cast_unsigned());
    acc
}

fn print_type_layouts() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        println!("\n=== rsql_driver Type Layouts ===");
        println!(
            "Value:            size={:3}, align={:2}, needs_drop={}",
            size_of::<Value>(),
            align_of::<Value>(),
            std::mem::needs_drop::<Value>()
        );
        println!(
            "ValueRef<'_>:     size={:3}, align={:2}, needs_drop={}",
            size_of::<ValueRef<'_>>(),
            align_of::<ValueRef<'_>>(),
            std::mem::needs_drop::<ValueRef<'_>>()
        );
        println!(
            "Error:            size={:3}, align={:2}, needs_drop={}",
            size_of::<Error>(),
            align_of::<Error>(),
            std::mem::needs_drop::<Error>()
        );
        println!(
            "Result<()>:       size={:3}, align={:2}, needs_drop={}",
            size_of::<Result<()>>(),
            align_of::<Result<()>>(),
            std::mem::needs_drop::<Result<()>>()
        );
        println!(
            "Result<bool>:     size={:3}, align={:2}, needs_drop={}",
            size_of::<Result<bool>>(),
            align_of::<Result<bool>>(),
            std::mem::needs_drop::<Result<bool>>()
        );
        println!(
            "Result<i64>:      size={:3}, align={:2}, needs_drop={}",
            size_of::<Result<i64>>(),
            align_of::<Result<i64>>(),
            std::mem::needs_drop::<Result<i64>>()
        );
        println!(
            "Result<Opt<i64>>: size={:3}, align={:2}, needs_drop={}",
            size_of::<Result<Option<i64>>>(),
            align_of::<Result<Option<i64>>>(),
            std::mem::needs_drop::<Result<Option<i64>>>()
        );
        println!(
            "Result<&str>:     size={:3}, align={:2}, needs_drop={}",
            size_of::<Result<&str>>(),
            align_of::<Result<&str>>(),
            std::mem::needs_drop::<Result<&str>>()
        );
        println!(
            "Result<ValueRef>: size={:3}, align={:2}, needs_drop={}",
            size_of::<Result<ValueRef<'_>>>(),
            align_of::<Result<ValueRef<'_>>>(),
            std::mem::needs_drop::<Result<ValueRef<'_>>>()
        );
        println!(
            "ParamRefs<'_>:    size={:3}, align={:2}, needs_drop={}",
            size_of::<ParamRefs<'_>>(),
            align_of::<ParamRefs<'_>>(),
            std::mem::needs_drop::<ParamRefs<'_>>()
        );
        println!(
            "ColumnData<'_>:   size={:3}, align={:2}, needs_drop={}",
            size_of::<ColumnData<'_>>(),
            align_of::<ColumnData<'_>>(),
            std::mem::needs_drop::<ColumnData<'_>>()
        );
        println!("================================\n");
    });
}

#[cfg(any(feature = "driver-rusqlite", feature = "driver-sqlite"))]
fn path_url(scheme: &str, path: &Path) -> String {
    let normalized = path
        .to_string_lossy()
        .replace(std::path::MAIN_SEPARATOR, "/");
    #[cfg(target_os = "windows")]
    let normalized = if normalized.starts_with('/') {
        normalized
    } else {
        format!("/{normalized}")
    };
    format!("{scheme}://{normalized}")
}

fn create_sqlite_db(path: &Path, count: usize) {
    let conn = rusqlite::Connection::open(path).expect("open sqlite");
    conn.execute_batch(
        "PRAGMA journal_mode=OFF; PRAGMA synchronous=OFF;
         CREATE TABLE bench (
            id INTEGER PRIMARY KEY,
            category INTEGER NOT NULL,
            score REAL NOT NULL,
            active INTEGER NOT NULL,
            code TEXT NOT NULL,
            payload TEXT NOT NULL,
            note TEXT,
            amount INTEGER NOT NULL
         );
         BEGIN;",
    )
    .expect("create table");
    {
        let mut stmt = conn
            .prepare(
                "INSERT INTO bench (id, category, score, active, code, payload, note, amount)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .expect("prepare");
        for index in 0..count {
            let ordinal = index + 1;
            let id = i64::try_from(ordinal).unwrap_or(0);
            let category = i64::try_from(ordinal % 100).unwrap_or(0);
            #[expect(clippy::cast_precision_loss, reason = "synthetic benchmark score")]
            let score = (id as f64) * 0.12345;
            let active = i64::from(ordinal % 2 == 0);
            let code = format!("CODE-{id:06}");
            let payload = format!("row-{id:06}-{PAYLOAD_PAD}");
            let note = (active == 1).then(|| format!("note-{id}"));
            stmt.execute(rusqlite::params![
                id,
                category,
                score,
                active,
                code,
                payload,
                note,
                id * 17
            ])
            .expect("insert");
        }
    }
    conn.execute_batch("COMMIT;").expect("commit");
}

fn build_typed_schema() -> Arc<ResultSchema> {
    ResultSchema::new(vec![
        ColumnInfo::with_type("id", DataType::I64, "INTEGER", Some(false)),
        ColumnInfo::with_type("category", DataType::I64, "INTEGER", Some(false)),
        ColumnInfo::with_type("score", DataType::F64, "REAL", Some(false)),
        ColumnInfo::with_type("active", DataType::I64, "INTEGER", Some(false)),
        ColumnInfo::with_type("code", DataType::Str, "TEXT", Some(false)),
        ColumnInfo::with_type("payload", DataType::Str, "TEXT", Some(false)),
        ColumnInfo::with_type("note", DataType::Str, "TEXT", Some(true)),
        ColumnInfo::with_type("amount", DataType::I64, "INTEGER", Some(false)),
    ])
}

fn build_unknown_schema() -> Arc<ResultSchema> {
    ResultSchema::from_names([
        "id", "category", "score", "active", "code", "payload", "note", "amount",
    ])
}

fn build_column_chunk(schema: Arc<ResultSchema>, count: usize) -> ColumnChunk {
    let mut chunk = ColumnChunk::with_capacity(schema, count);
    let mut code_buf = String::with_capacity(16);
    let mut payload_buf = String::with_capacity(160);
    let mut note_buf = String::with_capacity(16);
    for index in 0..count {
        let ordinal = index + 1;
        let id = i64::try_from(ordinal).unwrap_or(0);
        let category = i64::try_from(ordinal % 100).unwrap_or(0);
        #[expect(clippy::cast_precision_loss, reason = "synthetic benchmark score")]
        let score = (id as f64) * 0.12345;
        let active = i64::from(ordinal % 2 == 0);
        code_buf.clear();
        write!(&mut code_buf, "CODE-{id:06}").expect("format code");
        payload_buf.clear();
        write!(&mut payload_buf, "row-{id:06}-{PAYLOAD_PAD}").expect("format payload");
        chunk.push_cell(0, ValueRef::I64(id));
        chunk.push_cell(1, ValueRef::I64(category));
        chunk.push_cell(2, ValueRef::F64(score));
        chunk.push_cell(3, ValueRef::I64(active));
        chunk.push_cell(4, ValueRef::Str(&code_buf));
        chunk.push_cell(5, ValueRef::Str(&payload_buf));
        if active == 1 {
            note_buf.clear();
            write!(&mut note_buf, "note-{id}").expect("format note");
            chunk.push_cell(6, ValueRef::Str(&note_buf));
        } else {
            chunk.push_cell(6, ValueRef::Null);
        }
        chunk.push_cell(7, ValueRef::I64(id * 17));
        chunk.finish_row();
    }
    chunk
}

fn build_owned_rows(schema: &Arc<ResultSchema>, count: usize) -> Vec<OwnedRow> {
    (0..count)
        .map(|index| {
            let ordinal = index + 1;
            let id = i64::try_from(ordinal).unwrap_or(0);
            let category = i64::try_from(ordinal % 100).unwrap_or(0);
            #[expect(clippy::cast_precision_loss, reason = "synthetic benchmark score")]
            let score = (id as f64) * 0.12345;
            let active = i64::from(ordinal % 2 == 0);
            let code = format!("CODE-{id:06}");
            let payload = format!("row-{id:06}-{PAYLOAD_PAD}");
            let note = if active == 1 {
                Value::String(format!("note-{id}"))
            } else {
                Value::Null
            };
            OwnedRow::new(
                Arc::clone(schema),
                vec![
                    Value::I64(id),
                    Value::I64(category),
                    Value::F64(score),
                    Value::I64(active),
                    Value::String(code),
                    Value::String(payload),
                    note,
                    Value::I64(id * 17),
                ],
            )
        })
        .collect()
}

fn bench_rusqlite_scan_100k(criterion: &mut Criterion, large_db_path: &Path) {
    let mut scan_group = criterion.benchmark_group("raw_vs_rsql_rusqlite_scan_100k");
    scan_group.throughput(Throughput::Elements(LARGE_ROWS as u64));

    let raw_conn = rusqlite::Connection::open(large_db_path).expect("open raw");
    scan_group.bench_function("raw_rusqlite_2cols", |b| {
        b.iter(|| {
            let mut stmt = raw_conn.prepare_cached(SCAN_SQL).expect("prep");
            let mut rows = stmt.query([]).expect("query");
            let mut checksum = 0u64;
            while let Some(row) = rows.next().expect("next") {
                let id = row.get_ref_unwrap(0).as_i64().expect("id");
                let payload = row.get_ref_unwrap(5).as_str().expect("payload");
                checksum = checksum
                    .wrapping_add(id.cast_unsigned())
                    .wrapping_add(payload.len() as u64);
            }
            black_box(checksum)
        });
    });

    scan_group.bench_function("raw_rusqlite_8cols", |b| {
        b.iter(|| {
            let mut stmt = raw_conn.prepare_cached(SCAN_SQL).expect("prep");
            let mut rows = stmt.query([]).expect("query");
            let mut checksum = 0u64;
            while let Some(row) = rows.next().expect("next") {
                let decoded = FullRow {
                    id: row.get_ref_unwrap(0).as_i64().expect("id"),
                    category: row.get_ref_unwrap(1).as_i64().expect("cat"),
                    score: row.get_ref_unwrap(2).as_f64().expect("score"),
                    active: row.get_ref_unwrap(3).as_i64().expect("active"),
                    code: row.get_ref_unwrap(4).as_str().expect("code"),
                    payload: row.get_ref_unwrap(5).as_str().expect("payload"),
                    note: row.get_ref_unwrap(6).as_str_or_null().expect("note"),
                    amount: row.get_ref_unwrap(7).as_i64().expect("amount"),
                };
                checksum = checksum.wrapping_add(fold_full_row(&decoded));
            }
            black_box(checksum)
        });
    });

    #[cfg(feature = "driver-rusqlite")]
    bench_rsql_rusqlite_scan_100k(&mut scan_group, large_db_path);

    scan_group.finish();
}

#[cfg(feature = "driver-rusqlite")]
fn bench_rsql_rusqlite_scan_100k(
    scan_group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    large_db_path: &Path,
) {
    let runtime = Runtime::new().expect("rt");
    let url = path_url("rusqlite", large_db_path);
    let mut typed_conn = runtime
        .block_on(rsql_driver_rusqlite::Driver.connect(&url))
        .expect("connect");

    scan_group.bench_function("rsql_rusqlite_typed_row_2cols", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut res = typed_conn.query_refs(SCAN_SQL, &[]).await.expect("query");
                let mut checksum = 0u64;
                while let Some(row) = res.next().await.expect("row") {
                    let parsed: TwoColRow<'_> = row.decode().expect("decode");
                    checksum = checksum
                        .wrapping_add(parsed.id.cast_unsigned())
                        .wrapping_add(parsed.payload.len() as u64);
                }
                black_box(checksum)
            })
        });
    });

    scan_group.bench_function("rsql_rusqlite_typed_row_8cols", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut res = typed_conn.query_refs(SCAN_SQL, &[]).await.expect("query");
                let mut checksum = 0u64;
                while let Some(row) = res.next().await.expect("row") {
                    let parsed: FullRow<'_> = row.decode().expect("decode");
                    checksum = checksum.wrapping_add(fold_full_row(&parsed));
                }
                black_box(checksum)
            })
        });
    });

    scan_group.bench_function("rsql_rusqlite_batch_2cols", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut res = typed_conn.query_refs(SCAN_SQL, &[]).await.expect("query");
                let mut checksum = 0u64;
                while let Some(batch) = res.next_batch().await.expect("batch") {
                    if let Ok(ColumnData::I64 { values: ids, .. }) = batch.column(0) {
                        for &id in ids {
                            checksum = checksum.wrapping_add(id.cast_unsigned());
                        }
                    }
                    if let Ok(ColumnData::Str(strings)) = batch.column(5) {
                        for idx in 0..batch.num_rows() {
                            if let Some(s) = strings.get(idx) {
                                checksum = checksum.wrapping_add(s.len() as u64);
                            }
                        }
                    }
                }
                black_box(checksum)
            })
        });
    });

    let mut dyn_conn: Box<dyn Connection> = Box::new(DynConnection::new(typed_conn));
    scan_group.bench_function("rsql_rusqlite_dyn_row_8cols", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut res = dyn_conn.query_refs(SCAN_SQL, &[]).await.expect("query");
                let mut checksum = 0u64;
                while let Some(row) = res.next().await.expect("row") {
                    let parsed: FullRow<'_> = row.decode().expect("decode");
                    checksum = checksum.wrapping_add(fold_full_row(&parsed));
                }
                black_box(checksum)
            })
        });
    });

    scan_group.bench_function("rsql_rusqlite_from_batch_8cols", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut res = dyn_conn.query_refs(SCAN_SQL, &[]).await.expect("query");
                let mut checksum = 0u64;
                while let Some(batch) = res.next_batch().await.expect("batch") {
                    FullRow::visit_batch(batch, |row| {
                        checksum = checksum.wrapping_add(fold_full_row(&row));
                        Ok(())
                    })
                    .expect("visit_batch");
                }
                black_box(checksum)
            })
        });
    });
    runtime.block_on(dyn_conn.close()).expect("close");
    bench_rsql_rusqlite_local_scan_100k(scan_group, &url);
}

#[cfg(feature = "driver-rusqlite")]
fn bench_rsql_rusqlite_local_scan_100k(
    scan_group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    url: &str,
) {
    let mut local_conn = rsql_driver_rusqlite::Driver
        .connect_local(url)
        .expect("local connect");
    scan_group.bench_function("rsql_rusqlite_local_2cols", |b| {
        b.iter(|| {
            let mut stmt = local_conn.prepare(SCAN_SQL).expect("prep");
            let mut cursor = stmt.query(()).expect("query");
            let mut checksum = 0u64;
            while let Some(row) = cursor.next().expect("row") {
                let parsed: TwoColRow<'_> = row.decode().expect("decode");
                checksum = checksum
                    .wrapping_add(parsed.id.cast_unsigned())
                    .wrapping_add(parsed.payload.len() as u64);
            }
            black_box(checksum)
        });
    });
    scan_group.bench_function("rsql_rusqlite_local_8cols", |b| {
        b.iter(|| {
            let mut stmt = local_conn.prepare(SCAN_SQL).expect("prep");
            let mut cursor = stmt.query(()).expect("query");
            let mut checksum = 0u64;
            while let Some(row) = cursor.next().expect("row") {
                let parsed: FullRow<'_> = row.decode().expect("decode");
                checksum = checksum.wrapping_add(fold_full_row(&parsed));
            }
            black_box(checksum)
        });
    });
    local_conn.close().expect("close local");
}

fn bench_rusqlite_oltp_1000(criterion: &mut Criterion, medium_db_path: &Path) {
    let mut oltp_group = criterion.benchmark_group("raw_vs_rsql_rusqlite_oltp_1000");
    oltp_group.throughput(Throughput::Elements(OLTP_QUERIES.cast_unsigned()));

    let raw_oltp = rusqlite::Connection::open(medium_db_path).expect("open raw 10k");
    oltp_group.bench_function("raw_rusqlite_oltp_1000", |b| {
        b.iter(|| {
            let mut stmt = raw_oltp.prepare_cached(POINT_SQL).expect("prep");
            let mut checksum = 0u64;
            for key in 1..=OLTP_QUERIES {
                let mut rows = stmt.query([key]).expect("query");
                while let Some(row) = rows.next().expect("next") {
                    let id = row.get_ref_unwrap(0).as_i64().expect("id");
                    let payload = row.get_ref_unwrap(5).as_str().expect("payload");
                    checksum = checksum
                        .wrapping_add(id.cast_unsigned())
                        .wrapping_add(payload.len() as u64);
                }
            }
            black_box(checksum)
        });
    });

    #[cfg(feature = "driver-rusqlite")]
    bench_rsql_rusqlite_oltp_1000(&mut oltp_group, medium_db_path);

    oltp_group.finish();
}

#[cfg(feature = "driver-rusqlite")]
fn bench_rsql_rusqlite_oltp_1000(
    oltp_group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    medium_db_path: &Path,
) {
    let runtime = Runtime::new().expect("rt");
    let url = path_url("rusqlite", medium_db_path);
    let mut typed_conn = runtime
        .block_on(rsql_driver_rusqlite::Driver.connect(&url))
        .expect("connect");
    let stmt = runtime
        .block_on(typed_conn.prepare(POINT_SQL))
        .expect("prepare");

    oltp_group.bench_function("rsql_rusqlite_typed_refs_1000", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut checksum = 0u64;
                for key in 1..=OLTP_QUERIES {
                    let params = [ValueRef::I64(key)];
                    let mut res = typed_conn
                        .query_prepared_refs(&stmt, &params)
                        .await
                        .expect("query");
                    while let Some(row) = res.next().await.expect("row") {
                        let parsed: TwoColRow<'_> = row.decode().expect("decode");
                        checksum = checksum
                            .wrapping_add(parsed.id.cast_unsigned())
                            .wrapping_add(parsed.payload.len() as u64);
                    }
                }
                black_box(checksum)
            })
        });
    });

    oltp_group.bench_function("rsql_rusqlite_typed_tosql_1000", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut checksum = 0u64;
                for key in 1..=OLTP_QUERIES {
                    let mut res = typed_conn
                        .query_prepared(&stmt, (key,))
                        .await
                        .expect("query");
                    while let Some(row) = res.next().await.expect("row") {
                        let parsed: TwoColRow<'_> = row.decode().expect("decode");
                        checksum = checksum
                            .wrapping_add(parsed.id.cast_unsigned())
                            .wrapping_add(parsed.payload.len() as u64);
                    }
                }
                black_box(checksum)
            })
        });
    });

    let mut dyn_conn: Box<dyn Connection> = Box::new(DynConnection::new(typed_conn));
    oltp_group.bench_function("rsql_rusqlite_dyn_tosql_1000", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut checksum = 0u64;
                for key in 1..=OLTP_QUERIES {
                    let mut res = dyn_conn.query_prepared(&stmt, (key,)).await.expect("query");
                    while let Some(row) = res.next().await.expect("row") {
                        let parsed: TwoColRow<'_> = row.decode().expect("decode");
                        checksum = checksum
                            .wrapping_add(parsed.id.cast_unsigned())
                            .wrapping_add(parsed.payload.len() as u64);
                    }
                }
                black_box(checksum)
            })
        });
    });
    runtime.block_on(dyn_conn.close()).expect("close");
    bench_rsql_rusqlite_local_oltp_1000(oltp_group, &url);
}

#[cfg(feature = "driver-rusqlite")]
fn bench_rsql_rusqlite_local_oltp_1000(
    oltp_group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    url: &str,
) {
    let mut local_conn = rsql_driver_rusqlite::Driver
        .connect_local(url)
        .expect("local connect");
    oltp_group.bench_function("rsql_rusqlite_local_oltp_1000", |b| {
        b.iter(|| {
            let mut stmt = local_conn.prepare(POINT_SQL).expect("prep");
            let mut checksum = 0u64;
            for key in 1..=OLTP_QUERIES {
                let mut cursor = stmt.query((key,)).expect("query");
                while let Some(row) = cursor.next().expect("row") {
                    let parsed: TwoColRow<'_> = row.decode().expect("decode");
                    checksum = checksum
                        .wrapping_add(parsed.id.cast_unsigned())
                        .wrapping_add(parsed.payload.len() as u64);
                }
            }
            black_box(checksum)
        });
    });
    local_conn.close().expect("close local");
}

fn bench_raw_vs_rsql_rusqlite(criterion: &mut Criterion) {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let large_db_path = temp_dir.path().join("bench_100k.sqlite3");
    let medium_db_path = temp_dir.path().join("bench_10k.sqlite3");
    create_sqlite_db(&large_db_path, LARGE_ROWS);
    create_sqlite_db(&medium_db_path, MEDIUM_ROWS);

    bench_rusqlite_scan_100k(criterion, &large_db_path);
    bench_rusqlite_oltp_1000(criterion, &medium_db_path);
}

fn bench_sqlx_scan_10k(
    criterion: &mut Criterion,
    runtime: &Runtime,
    raw_sqlx: &mut sqlx::SqliteConnection,
    db_path: &Path,
) {
    let mut scan_group = criterion.benchmark_group("raw_vs_rsql_sqlx_sqlite_scan_10k");
    scan_group.throughput(Throughput::Elements(MEDIUM_ROWS as u64));

    scan_group.bench_function("raw_sqlx_sqlite_8cols", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut stream = sqlx::query(SCAN_SQL).fetch(&mut *raw_sqlx);
                let mut checksum = 0u64;
                while let Some(row) = stream.try_next().await.expect("row") {
                    let decoded = FullRow {
                        id: row.try_get(0).expect("id"),
                        category: row.try_get(1).expect("cat"),
                        score: row.try_get(2).expect("score"),
                        active: row.try_get(3).expect("active"),
                        code: row.try_get(4).expect("code"),
                        payload: row.try_get(5).expect("payload"),
                        note: row.try_get(6).expect("note"),
                        amount: row.try_get(7).expect("amount"),
                    };
                    checksum = checksum.wrapping_add(fold_full_row(&decoded));
                }
                black_box(checksum)
            })
        });
    });

    #[cfg(feature = "driver-sqlite")]
    bench_rsql_sqlx_scan_10k(&mut scan_group, runtime, db_path);

    let _ = db_path;
    scan_group.finish();
}

#[cfg(feature = "driver-sqlite")]
fn bench_rsql_sqlx_scan_10k(
    scan_group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    runtime: &Runtime,
    db_path: &Path,
) {
    let rsql_url = path_url("sqlite", db_path);
    let mut typed_conn = runtime
        .block_on(rsql_driver_sqlite::Driver.connect(&rsql_url))
        .expect("connect rsql sqlite");
    let stmt = runtime
        .block_on(typed_conn.prepare(SCAN_SQL))
        .expect("prepare");

    scan_group.bench_function("rsql_sqlite_typed_8cols", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut res = typed_conn
                    .query_prepared_refs(&stmt, &[])
                    .await
                    .expect("query");
                let mut checksum = 0u64;
                while let Some(row) = res.next().await.expect("row") {
                    let parsed: FullRow<'_> = row.decode().expect("decode");
                    checksum = checksum.wrapping_add(fold_full_row(&parsed));
                }
                black_box(checksum)
            })
        });
    });

    let mut dyn_conn: Box<dyn Connection> = Box::new(DynConnection::new(typed_conn));
    scan_group.bench_function("rsql_sqlite_dyn_8cols", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut res = dyn_conn
                    .query_prepared_refs(&stmt, &[])
                    .await
                    .expect("query");
                let mut checksum = 0u64;
                while let Some(row) = res.next().await.expect("row") {
                    let parsed: FullRow<'_> = row.decode().expect("decode");
                    checksum = checksum.wrapping_add(fold_full_row(&parsed));
                }
                black_box(checksum)
            })
        });
    });
    runtime.block_on(dyn_conn.close()).expect("close");
}

fn bench_sqlx_oltp_200(
    criterion: &mut Criterion,
    runtime: &Runtime,
    raw_sqlx: &mut sqlx::SqliteConnection,
    db_path: &Path,
) {
    let mut oltp_group = criterion.benchmark_group("raw_vs_rsql_sqlx_sqlite_oltp_200");
    oltp_group.throughput(Throughput::Elements(SQLX_OLTP_QUERIES.cast_unsigned()));

    oltp_group.bench_function("raw_sqlx_sqlite_oltp_200", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut checksum = 0u64;
                for key in 1..=SQLX_OLTP_QUERIES {
                    let mut stream = sqlx::query(POINT_SQL).bind(key).fetch(&mut *raw_sqlx);
                    while let Some(row) = stream.try_next().await.expect("row") {
                        let id: i64 = row.try_get(0).expect("id");
                        let payload: &str = row.try_get(5).expect("payload");
                        checksum = checksum
                            .wrapping_add(id.cast_unsigned())
                            .wrapping_add(payload.len() as u64);
                    }
                }
                black_box(checksum)
            })
        });
    });

    #[cfg(feature = "driver-sqlite")]
    bench_rsql_sqlx_oltp_200(&mut oltp_group, runtime, db_path);

    let _ = db_path;
    oltp_group.finish();
}

#[cfg(feature = "driver-sqlite")]
fn bench_rsql_sqlx_oltp_200(
    oltp_group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
    runtime: &Runtime,
    db_path: &Path,
) {
    let rsql_url = path_url("sqlite", db_path);
    let mut typed_conn = runtime
        .block_on(rsql_driver_sqlite::Driver.connect(&rsql_url))
        .expect("connect rsql sqlite");
    let stmt = runtime
        .block_on(typed_conn.prepare(POINT_SQL))
        .expect("prepare");

    oltp_group.bench_function("rsql_sqlite_typed_oltp_200", |b| {
        b.iter(|| {
            runtime.block_on(async {
                let mut checksum = 0u64;
                for key in 1..=SQLX_OLTP_QUERIES {
                    let params = [ValueRef::I64(key)];
                    let mut res = typed_conn
                        .query_prepared_refs(&stmt, &params)
                        .await
                        .expect("query");
                    while let Some(row) = res.next().await.expect("row") {
                        let parsed: TwoColRow<'_> = row.decode().expect("decode");
                        checksum = checksum
                            .wrapping_add(parsed.id.cast_unsigned())
                            .wrapping_add(parsed.payload.len() as u64);
                    }
                }
                black_box(checksum)
            })
        });
    });
    runtime.block_on(typed_conn.close()).expect("close");
}

fn bench_raw_vs_rsql_sqlx_sqlite(criterion: &mut Criterion) {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let db_path = temp_dir.path().join("bench_sqlx_10k.sqlite3");
    create_sqlite_db(&db_path, MEDIUM_ROWS);

    let runtime = Runtime::new().expect("rt");
    let sqlx_url = format!("sqlite://{}", db_path.to_string_lossy().replace('\\', "/"));
    let mut raw_sqlx = runtime
        .block_on(sqlx::SqliteConnection::connect(&sqlx_url))
        .expect("connect sqlx");

    bench_sqlx_scan_10k(criterion, &runtime, &mut raw_sqlx, &db_path);
    bench_sqlx_oltp_200(criterion, &runtime, &mut raw_sqlx, &db_path);

    runtime.block_on(raw_sqlx.close()).expect("close sqlx");
}

fn bench_micro_row_decode(criterion: &mut Criterion, chunk: &ColumnChunk, owned_rows: &[OwnedRow]) {
    let mut row_group = criterion.benchmark_group("micro_row_decode_10k");
    row_group.throughput(Throughput::Elements(MEDIUM_ROWS as u64));

    row_group.bench_function("chunk_dyn_row_8cols", |b| {
        b.iter(|| {
            let mut checksum = 0u64;
            for idx in 0..MEDIUM_ROWS {
                let view = chunk.row_view(idx).expect("row");
                let dyn_row: &dyn Row = &view;
                let parsed: FullRow<'_> = dyn_row.decode().expect("decode");
                checksum = checksum.wrapping_add(fold_full_row(&parsed));
            }
            black_box(checksum)
        });
    });

    row_group.bench_function("chunk_typed_row_8cols", |b| {
        b.iter(|| {
            let mut checksum = 0u64;
            for idx in 0..MEDIUM_ROWS {
                let view = chunk.row_view(idx).expect("row");
                let parsed: FullRow<'_> = view.decode().expect("decode");
                checksum = checksum.wrapping_add(fold_full_row(&parsed));
            }
            black_box(checksum)
        });
    });

    row_group.bench_function("chunk_dyn_row_2cols", |b| {
        b.iter(|| {
            let mut checksum = 0u64;
            for idx in 0..MEDIUM_ROWS {
                let view = chunk.row_view(idx).expect("row");
                let dyn_row: &dyn Row = &view;
                let parsed: TwoColRow<'_> = dyn_row.decode().expect("decode");
                checksum = checksum
                    .wrapping_add(parsed.id.cast_unsigned())
                    .wrapping_add(parsed.payload.len() as u64);
            }
            black_box(checksum)
        });
    });

    row_group.bench_function("chunk_direct_get_8cols", |b| {
        b.iter(|| {
            let mut checksum = 0u64;
            for idx in 0..MEDIUM_ROWS {
                let view = chunk.row_view(idx).expect("row");
                let decoded = FullRow {
                    id: view.get(0).expect("id"),
                    category: view.get(1).expect("cat"),
                    score: view.get(2).expect("score"),
                    active: view.get(3).expect("active"),
                    code: view.get(4).expect("code"),
                    payload: view.get(5).expect("payload"),
                    note: view.get(6).expect("note"),
                    amount: view.get(7).expect("amount"),
                };
                checksum = checksum.wrapping_add(fold_full_row(&decoded));
            }
            black_box(checksum)
        });
    });

    row_group.bench_function("owned_dyn_row_8cols", |b| {
        b.iter(|| {
            let mut checksum = 0u64;
            for row in owned_rows {
                let dyn_row: &dyn Row = row;
                let parsed: FullRow<'_> = dyn_row.decode().expect("decode");
                checksum = checksum.wrapping_add(fold_full_row(&parsed));
            }
            black_box(checksum)
        });
    });

    row_group.bench_function("chunk_from_batch_8cols", |b| {
        b.iter(|| {
            let mut checksum = 0u64;
            FullRow::visit_batch(chunk, |row| {
                checksum = checksum.wrapping_add(fold_full_row(&row));
                Ok(())
            })
            .expect("visit_batch");
            black_box(checksum)
        });
    });

    row_group.finish();
}

fn bench_micro_chunk_build(
    criterion: &mut Criterion,
    unknown_schema: &Arc<ResultSchema>,
    typed_schema: &Arc<ResultSchema>,
) {
    let mut chunk_group = criterion.benchmark_group("micro_column_chunk_build_10k");
    chunk_group.throughput(Throughput::Elements(MEDIUM_ROWS as u64));

    chunk_group.bench_function("unknown_schema_push", |b| {
        b.iter(|| black_box(build_column_chunk(Arc::clone(unknown_schema), MEDIUM_ROWS)));
    });
    chunk_group.bench_function("typed_schema_push", |b| {
        b.iter(|| black_box(build_column_chunk(Arc::clone(typed_schema), MEDIUM_ROWS)));
    });
    chunk_group.finish();
}

fn bench_micro_to_sql_params(criterion: &mut Criterion) {
    let mut param_group = criterion.benchmark_group("micro_to_sql_params_10k");
    param_group.throughput(Throughput::Elements(MEDIUM_ROWS as u64));
    let id = 42i64;
    let name = "Alice Johnson";
    let score = 99.5f64;
    let active = true;
    let opt_some: Option<i32> = Some(7);
    let opt_none: Option<&str> = None;
    let blob: &[u8] = b"binary_payload_bytes";
    let count_u32 = 123u32;

    param_group.bench_function("collect_params_4", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for _ in 0..MEDIUM_ROWS {
                let params: [&dyn ToSql; 4] = [&id, &name, &score, &opt_none];
                let refs = collect_params(black_box(&params));
                acc = acc.wrapping_add(refs.len());
                black_box(&refs);
            }
            black_box(acc)
        });
    });

    param_group.bench_function("collect_params_8", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for _ in 0..MEDIUM_ROWS {
                let params: [&dyn ToSql; 8] = [
                    &id, &name, &score, &active, &opt_some, &opt_none, &blob, &count_u32,
                ];
                let refs = collect_params(black_box(&params));
                acc = acc.wrapping_add(refs.len());
                black_box(&refs);
            }
            black_box(acc)
        });
    });

    param_group.bench_function("collect_params_12_spill", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for _ in 0..MEDIUM_ROWS {
                let params: [&dyn ToSql; 12] = [
                    &id, &name, &score, &active, &opt_some, &opt_none, &blob, &count_u32, &id,
                    &name, &score, &active,
                ];
                let refs = collect_params(black_box(&params));
                acc = acc.wrapping_add(refs.len());
                black_box(&refs);
            }
            black_box(acc)
        });
    });

    param_group.bench_function("tuple_params_4", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for _ in 0..MEDIUM_ROWS {
                let params = black_box((id, name, score, opt_none));
                let refs = params.as_value_refs();
                acc = acc.wrapping_add(refs.len());
                black_box(&refs);
            }
            black_box(acc)
        });
    });

    param_group.bench_function("tuple_params_8", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for _ in 0..MEDIUM_ROWS {
                let params =
                    black_box((id, name, score, active, opt_some, opt_none, blob, count_u32));
                let refs = params.as_value_refs();
                acc = acc.wrapping_add(refs.len());
                black_box(&refs);
            }
            black_box(acc)
        });
    });

    param_group.bench_function("tuple_params_12", |b| {
        b.iter(|| {
            let mut acc = 0usize;
            for _ in 0..MEDIUM_ROWS {
                let params = black_box((
                    id, name, score, active, opt_some, opt_none, blob, count_u32, id, name, score,
                    active,
                ));
                let refs = params.as_value_refs();
                acc = acc.wrapping_add(refs.len());
                black_box(&refs);
            }
            black_box(acc)
        });
    });
    param_group.finish();
}

fn bench_micro_dynamic_format(criterion: &mut Criterion, chunk: &ColumnChunk) {
    let mut fmt_group = criterion.benchmark_group("micro_dynamic_format_10k");
    fmt_group.throughput(Throughput::Elements(MEDIUM_ROWS as u64));

    fmt_group.bench_function("write_display_8cols", |b| {
        b.iter(|| {
            let mut scratch = String::with_capacity(256);
            let mut total_bytes = 0usize;
            for idx in 0..MEDIUM_ROWS {
                let view = chunk.row_view(idx).expect("row");
                let dyn_row: &dyn Row = &view;
                scratch.clear();
                for col in 0..8 {
                    let v = dyn_row.get_ref(col).expect("cell");
                    v.write_display(&mut scratch).expect("fmt");
                }
                total_bytes += scratch.len();
            }
            black_box(total_bytes)
        });
    });

    fmt_group.bench_function("serde_json_8cols", |b| {
        b.iter(|| {
            let mut buf = Vec::with_capacity(256);
            let mut total_bytes = 0usize;
            for idx in 0..MEDIUM_ROWS {
                let view = chunk.row_view(idx).expect("row");
                buf.clear();
                serde_json::to_writer(&mut buf, &RowSeq(&view)).expect("json");
                total_bytes += buf.len();
            }
            black_box(total_bytes)
        });
    });
    fmt_group.finish();
}

fn bench_micro_result_opts(criterion: &mut Criterion, typed_schema: &Arc<ResultSchema>) {
    let runtime = Runtime::new().expect("rt");
    let mut group = criterion.benchmark_group("micro_result_optimizations");
    group.throughput(Throughput::Elements(MEDIUM_ROWS as u64));

    group.bench_function("limit_batch_5k_of_10k", |b| {
        b.iter_batched(
            || build_column_chunk(Arc::clone(typed_schema), MEDIUM_ROWS),
            |chunk| {
                let mut limited = LimitQueryResult::new(SingleChunkQueryResult::new(chunk), 5_000);
                let checksum = runtime.block_on(async {
                    let mut checksum = 0u64;
                    while let Some(batch) = limited.next_batch().await.expect("batch") {
                        FullRow::visit_batch(batch, |row| {
                            checksum = checksum.wrapping_add(fold_full_row(&row));
                            Ok(())
                        })
                        .expect("visit");
                    }
                    checksum
                });
                (black_box(checksum), limited)
            },
            criterion::BatchSize::LargeInput,
        );
    });

    let mut flat_values = Vec::with_capacity(MEDIUM_ROWS * 8);
    for index in 0..MEDIUM_ROWS {
        let ordinal = index + 1;
        let id = i64::try_from(ordinal).unwrap_or(0);
        let category = i64::try_from(ordinal % 100).unwrap_or(0);
        let active = i64::from(ordinal % 2 == 0);
        #[expect(clippy::cast_precision_loss, reason = "synthetic benchmark score")]
        let score = (id as f64) * 0.12345;
        flat_values.push(Value::I64(id));
        flat_values.push(Value::I64(category));
        flat_values.push(Value::F64(score));
        flat_values.push(Value::I64(active));
        flat_values.push(Value::String(format!("CODE-{id:06}")));
        flat_values.push(Value::String(format!("row-{id:06}-{PAYLOAD_PAD}")));
        flat_values.push(if active == 1 {
            Value::String(format!("note-{id}"))
        } else {
            Value::Null
        });
        flat_values.push(Value::I64(id * 17));
    }
    group.bench_function("memory_from_flat_scan_10k", |b| {
        b.iter_batched(
            || {
                MemoryQueryResult::from_flat(Arc::clone(typed_schema), flat_values.clone())
                    .expect("flat")
            },
            |mut res| {
                let checksum = runtime.block_on(async {
                    let mut checksum = 0u64;
                    while let Some(row) = res.next().await.expect("row") {
                        let parsed: FullRow<'_> = row.decode().expect("decode");
                        checksum = checksum.wrapping_add(fold_full_row(&parsed));
                    }
                    checksum
                });
                (black_box(checksum), res)
            },
            criterion::BatchSize::LargeInput,
        );
    });

    bench_micro_decimal_temporal(&mut group);
    group.finish();
}

fn bench_micro_decimal_temporal(
    group: &mut criterion::BenchmarkGroup<'_, criterion::measurement::WallTime>,
) {
    let decimals: Vec<rust_decimal::Decimal> = (0..MEDIUM_ROWS)
        .map(|i| rust_decimal::Decimal::new(i64::try_from(i).unwrap_or(0) * 12345 - 500_000, 4))
        .collect();
    let dates: Vec<jiff::civil::Date> = (0..MEDIUM_ROWS)
        .map(|i| {
            let year = i16::try_from(2000 + (i % 30)).unwrap_or(2025);
            let month = i8::try_from(1 + (i % 12)).unwrap_or(1);
            let day = i8::try_from(1 + (i % 28)).unwrap_or(1);
            jiff::civil::Date::new(year, month, day).expect("date")
        })
        .collect();
    let times: Vec<jiff::civil::Time> = (0..MEDIUM_ROWS)
        .map(|i| {
            let h = i8::try_from(i % 24).unwrap_or(0);
            let m = i8::try_from(i % 60).unwrap_or(0);
            let s = i8::try_from((i * 7) % 60).unwrap_or(0);
            let ns = i32::try_from((i % 1000) * 1_000_000).unwrap_or(0);
            jiff::civil::Time::new(h, m, s, ns).expect("time")
        })
        .collect();

    group.bench_function("decimal_write_display_10k", |b| {
        b.iter(|| {
            let mut out = String::with_capacity(32);
            let mut total = 0usize;
            for &d in &decimals {
                out.clear();
                ValueRef::Decimal(d).write_display(&mut out).expect("fmt");
                total += out.len();
            }
            black_box(total)
        });
    });

    group.bench_function("temporal_write_display_10k", |b| {
        b.iter(|| {
            let mut out = String::with_capacity(64);
            let mut total = 0usize;
            for (&d, &t) in dates.iter().zip(&times) {
                let dt = jiff::civil::DateTime::from_parts(d, t);
                out.clear();
                ValueRef::Date(d).write_display(&mut out).expect("d");
                ValueRef::Time(t).write_display(&mut out).expect("t");
                ValueRef::DateTime(dt).write_display(&mut out).expect("dt");
                total += out.len();
            }
            black_box(total)
        });
    });
}

fn bench_driver_microbenchmarks(criterion: &mut Criterion) {
    let typed_schema = build_typed_schema();
    let unknown_schema = build_unknown_schema();
    let chunk = build_column_chunk(Arc::clone(&typed_schema), MEDIUM_ROWS);
    let owned_rows = build_owned_rows(&typed_schema, MEDIUM_ROWS);

    bench_micro_row_decode(criterion, &chunk, &owned_rows);
    bench_micro_chunk_build(criterion, &unknown_schema, &typed_schema);
    bench_micro_to_sql_params(criterion);
    bench_micro_dynamic_format(criterion, &chunk);
    bench_micro_result_opts(criterion, &typed_schema);
}

fn bench_all(criterion: &mut Criterion) {
    print_type_layouts();
    bench_raw_vs_rsql_rusqlite(criterion);
    bench_raw_vs_rsql_sqlx_sqlite(criterion);
    bench_driver_microbenchmarks(criterion);
}

criterion_group!(
    name = benches;
    config = Criterion::default()
        .sample_size(10)
        .measurement_time(Duration::from_secs(2));
    targets = bench_all
);
criterion_main!(benches);
