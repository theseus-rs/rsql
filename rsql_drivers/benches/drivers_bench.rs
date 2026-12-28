//! Permanent performance benchmarks for `rsql_drivers` covering Small, Medium, and Large
//! datasets across streaming row scans, `ColumnBatch` columnar scans, `#[derive(FromRow)]`,
//! prepared-statement OLTP point lookups, early-stop `LimitQueryResult`, and connection pooling.

#![expect(
    clippy::expect_used,
    reason = "criterion benchmarks expect deterministic fixture setup"
)]

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
#[cfg(feature = "driver-csv")]
use rsql_driver::ConnectionExt;
#[cfg(feature = "driver-rusqlite")]
use rsql_driver::{ColumnData, LimitQueryResult, ValueRef};
use rsql_driver::{FromRow, MemoryQueryResult, QueryResultExt, RowExt, Value};
use std::hint::black_box;
use std::time::Duration;
use tokio::runtime::Runtime;

const SMALL_ROWS: usize = 100;
const MEDIUM_ROWS: usize = 10_000;
const LARGE_ROWS: usize = 100_000;
const PAYLOAD_PAD: &str = "lorem_ipsum_dolor_sit_amet_consectetur_adipiscing_elit_sed_do_eiusmod_tempor_incididunt_ut_labore_et_dolore_magna_aliqua";

#[derive(Debug, FromRow)]
struct BenchRow<'a> {
    #[rsql(column = 0)]
    id: i64,
    #[rsql(column = 5)]
    payload: &'a str,
}

fn build_memory_rows(count: usize) -> Vec<Vec<Value>> {
    (0..count)
        .map(|index| {
            let ordinal = index + 1;
            let id = i64::try_from(ordinal).unwrap_or(0);
            let category = i32::try_from(ordinal % 100).unwrap_or(0);
            #[expect(
                clippy::cast_precision_loss,
                reason = "synthetic benchmark score does not require exact integer precision"
            )]
            let score = (id as f64) * 0.12345;
            let active = ordinal % 2 == 0;
            let code = format!("CODE-{id:06}");
            let payload = format!("row-{id:06}-{PAYLOAD_PAD}");
            let note = if active {
                Value::String(format!("note-{id}"))
            } else {
                Value::Null
            };
            vec![
                Value::I64(id),
                Value::I32(category),
                Value::F64(score),
                Value::Bool(active),
                Value::String(code),
                Value::String(payload),
                note,
                Value::I64(id * 17),
            ]
        })
        .collect()
}

fn column_names() -> Vec<String> {
    vec![
        "id".to_string(),
        "category".to_string(),
        "score".to_string(),
        "active".to_string(),
        "code".to_string(),
        "payload".to_string(),
        "note".to_string(),
        "amount".to_string(),
    ]
}

fn bench_memory_cursor(criterion: &mut Criterion) {
    let runtime = Runtime::new().expect("tokio runtime");
    let mut group = criterion.benchmark_group("memory_cursor_from_row");
    for (tier, count) in [("small", SMALL_ROWS), ("medium", MEDIUM_ROWS)] {
        let cols = column_names();
        let rows = build_memory_rows(count);
        group.throughput(Throughput::Elements(u64::try_from(count).unwrap_or(0)));
        group.bench_function(tier, |bencher| {
            bencher.to_async(&runtime).iter(|| {
                let cols = cols.clone();
                let rows = rows.clone();
                async move {
                    let mut result = MemoryQueryResult::new(cols, rows);
                    let mut checksum = 0u64;
                    while let Some(row) = result.next().await.expect("row") {
                        let decoded: BenchRow<'_> = row.decode().expect("decode");
                        checksum = checksum
                            .wrapping_add(u64::try_from(decoded.id).unwrap_or(0))
                            .wrapping_add(u64::try_from(decoded.payload.len()).unwrap_or(0));
                    }
                    black_box(checksum)
                }
            });
        });
    }
    group.finish();
}

#[cfg(any(feature = "driver-rusqlite", feature = "driver-csv"))]
fn path_url(scheme: &str, path: &std::path::Path) -> String {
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

#[cfg(feature = "driver-rusqlite")]
fn setup_sqlite_fixture(dir: &std::path::Path, tier: &str, count: usize) -> String {
    let db_path = dir.join(format!("bench_{tier}.sqlite3"));
    let url = path_url("rusqlite", &db_path);
    let runtime = Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        use rsql_driver::{TypedConnection, TypedDriver};
        let mut conn = rsql_driver_rusqlite::Driver
            .connect(&url)
            .await
            .expect("connect rusqlite");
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
        .await
        .expect("create table");
        let stmt = conn
            .prepare(
                "INSERT INTO bench (id, category, score, active, code, payload, note, amount)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .await
            .expect("prepare insert");
        for index in 0..count {
            let ordinal = index + 1;
            let id = i64::try_from(ordinal).unwrap_or(0);
            let category = i64::try_from(ordinal % 100).unwrap_or(0);
            #[expect(clippy::cast_precision_loss, reason = "synthetic benchmark score")]
            let score = (id as f64) * 0.12345;
            let active = i64::from(ordinal % 2 == 0);
            let code = format!("CODE-{id:06}");
            let payload = format!("row-{id:06}-{PAYLOAD_PAD}");
            let note_str = format!("note-{id}");
            let note = if active == 1 {
                ValueRef::Str(&note_str)
            } else {
                ValueRef::Null
            };
            let params = [
                ValueRef::I64(id),
                ValueRef::I64(category),
                ValueRef::F64(score),
                ValueRef::I64(active),
                ValueRef::Str(&code),
                ValueRef::Str(&payload),
                note,
                ValueRef::I64(id * 17),
            ];
            let _ = conn
                .execute_prepared_refs(&stmt, &params)
                .await
                .expect("insert row");
        }
        conn.execute_batch("COMMIT;").await.expect("commit");
        conn.close().await.expect("close");
    });
    url
}

#[cfg(feature = "driver-rusqlite")]
fn bench_rusqlite_tiers(criterion: &mut Criterion) {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let small_url = setup_sqlite_fixture(temp_dir.path(), "small", SMALL_ROWS);
    let medium_url = setup_sqlite_fixture(temp_dir.path(), "medium", MEDIUM_ROWS);
    let large_url = setup_sqlite_fixture(temp_dir.path(), "large", LARGE_ROWS);
    let runtime = Runtime::new().expect("tokio runtime");

    bench_rusqlite_scans(criterion, &runtime, &small_url, &medium_url, &large_url);
    bench_rusqlite_limit(criterion, &runtime, &large_url);
    bench_rusqlite_oltp(criterion, &runtime, &medium_url);
}

#[cfg(feature = "driver-rusqlite")]
fn bench_rusqlite_scans(
    criterion: &mut Criterion,
    runtime: &Runtime,
    small_url: &str,
    medium_url: &str,
    large_url: &str,
) {
    use rsql_driver::{TypedConnection, TypedDriver};

    let mut scan_group = criterion.benchmark_group("rusqlite_streaming_scan");
    for (tier, count, url) in [
        ("small", SMALL_ROWS, small_url),
        ("medium", MEDIUM_ROWS, medium_url),
        ("large", LARGE_ROWS, large_url),
    ] {
        scan_group.throughput(Throughput::Elements(u64::try_from(count).unwrap_or(0)));
        scan_group.bench_function(format!("row_{tier}"), |bencher| {
            bencher.to_async(runtime).iter(|| async {
                let mut conn = rsql_driver_rusqlite::Driver
                    .connect(url)
                    .await
                    .expect("connect");
                let mut res = conn
                    .query_refs(
                        "SELECT id, category, score, active, code, payload, note, amount FROM bench",
                        &[],
                    )
                    .await
                    .expect("query");
                let mut checksum = 0u64;
                while let Some(row) = res.next().await.expect("row") {
                    let parsed: BenchRow<'_> = row.decode().expect("decode");
                    checksum = checksum
                        .wrapping_add(u64::try_from(parsed.id).unwrap_or(0))
                        .wrapping_add(u64::try_from(parsed.payload.len()).unwrap_or(0));
                }
                drop(res);
                conn.close().await.expect("close");
                black_box(checksum)
            });
        });
        scan_group.bench_function(format!("batch_{tier}"), |bencher| {
            bencher.to_async(runtime).iter(|| async {
                let mut conn = rsql_driver_rusqlite::Driver
                    .connect(url)
                    .await
                    .expect("connect");
                let mut res = conn
                    .query_refs(
                        "SELECT id, category, score, active, code, payload, note, amount FROM bench",
                        &[],
                    )
                    .await
                    .expect("query");
                let mut checksum = 0u64;
                while let Some(batch) = res.next_batch().await.expect("batch") {
                    if let Ok(ColumnData::I64 { values: ids, .. }) = batch.column(0) {
                        for &id in ids {
                            checksum = checksum.wrapping_add(u64::try_from(id).unwrap_or(0));
                        }
                    }
                    if let Ok(ColumnData::Str(strings)) = batch.column(5) {
                        for idx in 0..batch.num_rows() {
                            if let Some(s) = strings.get(idx) {
                                checksum =
                                    checksum.wrapping_add(u64::try_from(s.len()).unwrap_or(0));
                            }
                        }
                    }
                }
                drop(res);
                conn.close().await.expect("close");
                black_box(checksum)
            });
        });
    }
    scan_group.finish();
}

#[cfg(feature = "driver-rusqlite")]
fn bench_rusqlite_limit(criterion: &mut Criterion, runtime: &Runtime, large_url: &str) {
    use rsql_driver::{TypedConnection, TypedDriver};

    let mut limit_group = criterion.benchmark_group("rusqlite_large_early_limit_100");
    limit_group.throughput(Throughput::Elements(100));
    limit_group.bench_function("limit_100", |bencher| {
        bencher.to_async(runtime).iter(|| async {
            let mut conn = rsql_driver_rusqlite::Driver
                .connect(large_url)
                .await
                .expect("connect");
            let res = conn
                .query_refs(
                    "SELECT id, category, score, active, code, payload, note, amount FROM bench",
                    &[],
                )
                .await
                .expect("query");
            let mut limited = LimitQueryResult::new(res, 100);
            let mut rows = 0u64;
            while limited.next().await.expect("row").is_some() {
                rows += 1;
            }
            drop(limited);
            conn.close().await.expect("close");
            black_box(rows)
        });
    });
    limit_group.finish();
}

#[cfg(feature = "driver-rusqlite")]
fn bench_rusqlite_oltp(criterion: &mut Criterion, runtime: &Runtime, medium_url: &str) {
    use rsql_driver::{Pool, PoolConfig, TypedConnection, TypedDriver};

    let mut oltp_group = criterion.benchmark_group("rusqlite_oltp_prepared");
    oltp_group.throughput(Throughput::Elements(200));
    oltp_group.bench_function("prepared_200_point_queries", |bencher| {
        bencher.to_async(runtime).iter(|| async {
            let mut conn = rsql_driver_rusqlite::Driver
                .connect(medium_url)
                .await
                .expect("connect");
            let stmt = conn
                .prepare("SELECT id, category, score, active, code, payload, note, amount FROM bench WHERE id = ?")
                .await
                .expect("prepare");
            let mut checksum = 0u64;
            for key in 1..=200i64 {
                let params = [ValueRef::I64(key)];
                let mut res = conn.query_prepared_refs(&stmt, &params).await.expect("query");
                while let Some(row) = res.next().await.expect("row") {
                    let parsed: BenchRow<'_> = row.decode().expect("decode");
                    checksum = checksum.wrapping_add(u64::try_from(parsed.id).unwrap_or(0));
                }
            }
            conn.close().await.expect("close");
            black_box(checksum)
        });
    });
    oltp_group.bench_function("pool_4x50_point_queries", |bencher| {
        bencher.to_async(runtime).iter(|| async {
            let pool = Pool::new(
                rsql_driver_rusqlite::Driver,
                medium_url,
                PoolConfig {
                    max_connections: 4,
                    ..Default::default()
                },
            );
            let mut handles = Vec::new();
            for worker in 0..4i64 {
                let pool = pool.clone();
                handles.push(tokio::spawn(async move {
                    let mut sum = 0u64;
                    for step in 0..50i64 {
                        let id = worker * 50 + step + 1;
                        let params = [ValueRef::I64(id)];
                        let mut conn = pool.get().await.expect("acquire");
                        let mut res = conn
                            .query_refs(
                                "SELECT id, category, score, active, code, payload, note, amount FROM bench WHERE id = ?",
                                &params,
                            )
                            .await
                            .expect("query");
                        while let Some(row) = res.next().await.expect("row") {
                            let parsed: BenchRow<'_> = row.decode().expect("decode");
                            sum = sum.wrapping_add(u64::try_from(parsed.id).unwrap_or(0));
                        }
                        drop(res);
                        drop(conn);
                    }
                    sum
                }));
            }
            let mut total = 0u64;
            for handle in handles {
                total = total.wrapping_add(handle.await.expect("join"));
            }
            pool.close_idle().await;
            black_box(total)
        });
    });
    oltp_group.finish();
}

#[cfg(feature = "driver-csv")]
fn write_csv_fixture(csv_path: &std::path::Path) {
    use std::fs::File;
    use std::io::{BufWriter, Write};

    let mut writer = BufWriter::new(File::create(csv_path).expect("create csv"));
    writeln!(writer, "id,category,score,active,code,payload,note,amount").expect("header");
    for index in 0..LARGE_ROWS {
        let id = index + 1;
        #[expect(clippy::cast_precision_loss, reason = "synthetic benchmark score")]
        let score = (id as f64) * 0.12345;
        writeln!(
            writer,
            "{id},{},{score:.5},{},CODE-{id:06},row-{id:06}-{PAYLOAD_PAD},note-{id},{}",
            id % 100,
            id % 2 == 0,
            id * 17
        )
        .expect("row");
    }
    writer.flush().expect("flush");
}

#[cfg(feature = "driver-csv")]
fn bench_csv_lazy_limit(criterion: &mut Criterion) {
    let temp_dir = tempfile::tempdir().expect("tempdir");
    let csv_path = temp_dir.path().join("bench_large.csv");
    write_csv_fixture(&csv_path);

    let url = path_url("csv", &csv_path);
    let runtime = Runtime::new().expect("tokio runtime");
    let mut group = criterion.benchmark_group("csv_lazy_scanner");
    group.throughput(Throughput::Elements(100));
    group.bench_function("large_sql_limit_100", |bencher| {
        bencher.to_async(&runtime).iter(|| async {
            rsql_drivers::DriverManager::initialize().expect("init");
            let mut conn = rsql_drivers::DriverManager::connect(&url)
                .await
                .expect("connect");
            let mut res = conn
                .query(
                    "SELECT id, category, score, active, code, payload, note, amount FROM bench_large LIMIT 100",
                    (),
                )
                .await
                .expect("query");
            let mut rows = 0u64;
            while res.next().await.expect("row").is_some() {
                rows += 1;
            }
            drop(res);
            conn.close().await.expect("close");
            black_box(rows)
        });
    });
    group.finish();
}

fn bench_drivers(criterion: &mut Criterion) {
    bench_memory_cursor(criterion);
    #[cfg(feature = "driver-rusqlite")]
    bench_rusqlite_tiers(criterion);
    #[cfg(feature = "driver-csv")]
    bench_csv_lazy_limit(criterion);
}

criterion_group!(
    name = benches;
    config = Criterion::default()
        .sample_size(10)
        .measurement_time(Duration::from_secs(3));
    targets = bench_drivers
);
criterion_main!(benches);
