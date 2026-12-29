#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use jiff::civil::{Date, DateTime, Time};
use rsql_driver::{ConnectionExt, DriverManager, QueryResultExt, Row, Value};
use rust_decimal::Decimal;
use std::env;
use std::sync::Arc;
use std::time::Duration;
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{GenericImage, ImageExt};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[expect(
    clippy::too_many_lines,
    reason = "integration test exercises DDL, parameterized DML/SELECT, data types, and metadata"
)]
#[tokio::test]
async fn bigquery_driver_round_trip_types_and_metadata() -> Result {
    if env::var("CI").unwrap_or_default() == "true" && env::consts::OS != "linux" {
        eprintln!("Skipping CI test on non-linux platform");
        return Ok(());
    }

    let container = GenericImage::new("ghcr.io/goccy/bigquery-emulator", "latest")
        .with_exposed_port(9050.tcp())
        .with_wait_for(WaitFor::message_on_either_std("REST server listening"))
        .with_cmd(["--project=test-project", "--dataset=test_dataset"])
        .with_startup_timeout(Duration::from_secs(120))
        .start()
        .await?;
    let port = container.get_host_port_ipv4(9050).await?;
    let url = format!("bigquery://127.0.0.1:{port}/test-project/test_dataset?scheme=http");

    DriverManager::add(Arc::new(rsql_driver_bigquery::Driver))?;
    let mut connection = DriverManager::connect(&url).await?;
    assert_eq!(connection.url(), url);

    connection
        .execute(
            "CREATE TABLE test_dataset.users (id INT64, name STRING, active BOOL, score FLOAT64)",
            (),
        )
        .await?;

    let _ = connection
        .execute(
            "INSERT INTO test_dataset.users (id, name, active, score) VALUES (?, ?, ?, ?)",
            (1i64, "Alice", true, 9.5f64),
        )
        .await?;
    let _ = connection
        .execute(
            "INSERT INTO test_dataset.users (id, name, active, score) VALUES (?, ?, ?, ?)",
            (2i64, "Bob", false, 7.25f64),
        )
        .await?;

    let mut result = connection
        .query(
            "SELECT id, name, active, score FROM test_dataset.users WHERE id = ?",
            (1i64,),
        )
        .await?;
    assert_eq!(
        result.schema().column_names().collect::<Vec<_>>(),
        vec!["id", "name", "active", "score"]
    );
    let row = result.next().await?.map(Row::to_owned_values).transpose()?;
    assert_eq!(
        row,
        Some(vec![
            Value::I64(1),
            Value::String("Alice".to_string()),
            Value::Bool(true),
            Value::F64(9.5),
        ])
    );
    assert!(result.next().await?.is_none());
    drop(result);

    // Exercise scalar, temporal, binary, numeric, array, and struct types
    let mut types_result = connection
        .query(
            "SELECT \
                CAST(NULL AS INT64) AS c_null, \
                true AS c_bool, \
                42 AS c_int, \
                2.5 AS c_float, \
                NUMERIC '12.34' AS c_num, \
                'hello' AS c_str, \
                b'abc' AS c_bytes, \
                DATE '2026-05-01' AS c_date, \
                TIME '12:30:45' AS c_time, \
                DATETIME '2026-05-01 12:30:45' AS c_dt, \
                ['x', 'y'] AS c_arr",
            (),
        )
        .await?;
    let type_row = types_result
        .next()
        .await?
        .map(Row::to_owned_values)
        .transpose()?;
    assert_eq!(
        type_row,
        Some(vec![
            Value::Null,
            Value::Bool(true),
            Value::I64(42),
            Value::F64(2.5),
            Value::Decimal(Decimal::new(1234, 2)),
            Value::String("hello".to_string()),
            Value::Bytes(b"abc".to_vec()),
            Value::Date(Date::constant(2026, 5, 1)),
            Value::Time(Time::constant(12, 30, 45, 0)),
            Value::DateTime(DateTime::constant(2026, 5, 1, 12, 30, 45, 0)),
            Value::Array(vec![
                Value::String("x".to_string()),
                Value::String("y".to_string()),
            ]),
        ])
    );
    drop(types_result);

    // Metadata inspection
    let metadata = connection.metadata().await?;
    let catalog = metadata
        .current_catalog()
        .ok_or("missing current catalog")?;
    assert_eq!(catalog.name(), "test-project");
    let schema = catalog
        .current_schema()
        .ok_or("missing current dataset schema")?;
    assert_eq!(schema.name(), "test_dataset");
    let users = schema.get("users").ok_or("missing users table")?;
    assert_eq!(users.columns().count(), 4);

    // Invalid SQL error path
    assert!(
        connection
            .query("SELECT * FROM test_dataset.nonexistent", ())
            .await
            .is_err()
    );

    connection.close().await?;
    container.stop().await?;
    container.rm().await?;
    Ok(())
}
