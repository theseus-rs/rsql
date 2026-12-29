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
use uuid::Uuid;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[expect(
    clippy::too_many_lines,
    reason = "integration test exercises DDL, DML, parameterized queries, data types, and metadata"
)]
#[tokio::test]
async fn trino_driver_round_trip_types_and_metadata() -> Result {
    if env::var("CI").unwrap_or_default() == "true" && env::consts::OS != "linux" {
        eprintln!("Skipping CI test on non-linux platform");
        return Ok(());
    }

    let container = GenericImage::new("trinodb/trino", "latest")
        .with_exposed_port(8080.tcp())
        .with_wait_for(WaitFor::message_on_either_std("SERVER STARTED"))
        .with_startup_timeout(Duration::from_secs(120))
        .start()
        .await?;
    let port = container.get_host_port_ipv4(8080).await?;
    let url = format!("trino://rsql@127.0.0.1:{port}/memory/default?scheme=http");

    DriverManager::add(Arc::new(rsql_driver_trino::Driver))?;
    let mut connection = DriverManager::connect(&url).await?;
    assert_eq!(connection.url(), url);

    connection
        .execute(
            "CREATE TABLE users (id BIGINT, name VARCHAR, active BOOLEAN, score DOUBLE)",
            (),
        )
        .await?;
    connection
        .execute(
            "CREATE VIEW active_users AS SELECT id, name FROM users WHERE active = true",
            (),
        )
        .await?;

    let inserted = connection
        .execute(
            "INSERT INTO users VALUES (?, ?, ?, ?)",
            (1i64, "Alice", true, 9.5f64),
        )
        .await?;
    assert_eq!(inserted, 1);

    let inserted2 = connection
        .execute(
            "INSERT INTO users VALUES (?, ?, ?, ?)",
            (2i64, "Bob", false, 7.25f64),
        )
        .await?;
    assert_eq!(inserted2, 1);

    let mut result = connection
        .query(
            "SELECT id, name, active, score FROM users WHERE id = ? ORDER BY id",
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

    // Exercise wide range of Trino scalar and complex types
    let sample_uuid = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000")?;
    let mut types_result = connection
        .query(
            "SELECT \
                CAST(NULL AS INTEGER) AS c_null, \
                true AS c_bool, \
                TINYINT '7' AS c_i8, \
                SMALLINT '300' AS c_i16, \
                INTEGER '42' AS c_i32, \
                BIGINT '9000000000' AS c_i64, \
                REAL '1.5' AS c_f32, \
                DOUBLE '2.5' AS c_f64, \
                DECIMAL '12.34' AS c_dec, \
                'hello' AS c_str, \
                X'deadbeef' AS c_bytes, \
                DATE '2026-05-01' AS c_date, \
                TIME '12:30:45' AS c_time, \
                TIMESTAMP '2026-05-01 12:30:45' AS c_ts, \
                UUID '550e8400-e29b-41d4-a716-446655440000' AS c_uuid, \
                ARRAY[1, 2] AS c_arr",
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
            Value::I8(7),
            Value::I16(300),
            Value::I32(42),
            Value::I64(9_000_000_000),
            Value::F32(1.5),
            Value::F64(2.5),
            Value::Decimal(Decimal::new(1234, 2)),
            Value::String("hello".to_string()),
            Value::Bytes(vec![0xde, 0xad, 0xbe, 0xef]),
            Value::Date(Date::constant(2026, 5, 1)),
            Value::Time(Time::constant(12, 30, 45, 0)),
            Value::DateTime(DateTime::constant(2026, 5, 1, 12, 30, 45, 0)),
            Value::Uuid(sample_uuid),
            Value::Array(vec![Value::I64(1), Value::I64(2)]),
        ])
    );
    drop(types_result);

    // Metadata inspection
    let metadata = connection.metadata().await?;
    let catalog = metadata
        .current_catalog()
        .ok_or("missing current catalog")?;
    assert_eq!(catalog.name(), "memory");
    let schema = catalog.current_schema().ok_or("missing current schema")?;
    assert_eq!(schema.name(), "default");
    let users = schema.get("users").ok_or("missing users table")?;
    assert_eq!(users.columns().count(), 4);
    assert!(schema.get_view("active_users").is_some());

    // Error paths
    assert!(
        connection
            .query("SELECT * FROM no_such_table", ())
            .await
            .is_err()
    );

    connection.close().await?;
    container.stop().await?;
    container.rm().await?;
    Ok(())
}
