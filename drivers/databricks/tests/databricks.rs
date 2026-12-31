#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use jiff::civil::Date;
use rsql_driver::{ConnectionExt, DriverManager, QueryResultExt, Row, Value};
use rust_decimal::Decimal;
use serde_json::{Value as JsonValue, json};
use std::env;
use std::sync::Arc;
use std::time::Duration;
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{GenericImage, ImageExt};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[expect(
    clippy::too_many_lines,
    reason = "integration test exercises MiniLake setup, DDL, DML, data types, and Unity Catalog metadata"
)]
#[tokio::test]
async fn databricks_driver_round_trip_types_and_metadata() -> Result {
    if env::var("CI").unwrap_or_default() == "true" && env::consts::OS != "linux" {
        eprintln!("Skipping CI test on non-linux platform");
        return Ok(());
    }

    let container = GenericImage::new("ghcr.io/dmux/minilake", "latest")
        .with_exposed_port(8000.tcp())
        .with_wait_for(WaitFor::seconds(3))
        .with_env_var("MINILAKE_SPARK_PREWARM", "0")
        .with_startup_timeout(Duration::from_secs(120))
        .start()
        .await?;
    let port = container.get_host_port_ipv4(8000).await?;
    let base_http = format!("http://127.0.0.1:{port}");
    #[cfg(all(feature = "tls-rustls-ring", not(target_family = "wasm")))]
    #[expect(
        deprecated,
        reason = "tls-rustls-ring explicitly selects the ring crypto provider"
    )]
    {
        let _install = rustls::crypto::ring::default_provider().install_default();
    }
    let http = reqwest::Client::new();

    // Wait for MiniLake HTTP server to become ready
    for _ in 0..30 {
        if http
            .get(format!("{base_http}/api/2.1/unity-catalog/catalogs"))
            .send()
            .await
            .is_ok_and(|resp| resp.status().is_success())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // Create a SQL warehouse, catalog, and schema in MiniLake
    let wh_resp: JsonValue = http
        .post(format!("{base_http}/api/2.0/sql/warehouses"))
        .header("Authorization", "Bearer test-token")
        .json(&json!({"name": "rsql-test-wh", "cluster_size": "2X-Small"}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let warehouse_id = wh_resp
        .get("id")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| format!("missing warehouse id in response: {wh_resp}"))?;

    http.post(format!("{base_http}/api/2.1/unity-catalog/catalogs"))
        .header("Authorization", "Bearer test-token")
        .json(&json!({"name": "demo"}))
        .send()
        .await?
        .error_for_status()?;
    http.post(format!("{base_http}/api/2.1/unity-catalog/schemas"))
        .header("Authorization", "Bearer test-token")
        .json(&json!({"name": "analytics", "catalog_name": "demo"}))
        .send()
        .await?
        .error_for_status()?;

    let url = format!(
        "databricks://:test-token@127.0.0.1:{port}/demo/analytics?warehouse_id={warehouse_id}&scheme=http"
    );

    DriverManager::add(Arc::new(rsql_driver_databricks::Driver))?;
    let mut connection = DriverManager::connect(&url).await?;
    assert_eq!(connection.url(), url);

    connection
        .execute(
            "CREATE TABLE users (id BIGINT, name STRING, active BOOLEAN, score DOUBLE)",
            (),
        )
        .await?;
    let inserted = connection
        .execute("INSERT INTO users VALUES (1, 'Alice', true, 9.5)", ())
        .await?;
    assert_eq!(inserted, 1);
    let _ = connection
        .execute("INSERT INTO users VALUES (2, 'Bob', false, 7.25)", ())
        .await?;

    let mut result = connection
        .query("SELECT id, name, active, score FROM users ORDER BY id", ())
        .await?;
    assert_eq!(
        result.schema().column_names().collect::<Vec<_>>(),
        vec!["id", "name", "active", "score"]
    );
    let row1 = result.next().await?.map(Row::to_owned_values).transpose()?;
    assert_eq!(
        row1,
        Some(vec![
            Value::I64(1),
            Value::String("Alice".to_string()),
            Value::Bool(true),
            Value::F64(9.5),
        ])
    );
    let row2 = result.next().await?.map(Row::to_owned_values).transpose()?;
    assert_eq!(
        row2,
        Some(vec![
            Value::I64(2),
            Value::String("Bob".to_string()),
            Value::Bool(false),
            Value::F64(7.25),
        ])
    );
    assert!(result.next().await?.is_none());
    drop(result);

    // Exercise scalar SQL types
    let mut types_result = connection
        .query(
            "SELECT \
                CAST(NULL AS INT) AS c_null, \
                true AS c_bool, \
                CAST(42 AS INT) AS c_int, \
                CAST(9000000000 AS BIGINT) AS c_bigint, \
                CAST(2.5 AS DOUBLE) AS c_double, \
                CAST(12.34 AS DECIMAL(10, 2)) AS c_dec, \
                'hello' AS c_str, \
                DATE '2026-05-01' AS c_date",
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
            Value::I32(42),
            Value::I64(9_000_000_000),
            Value::F64(2.5),
            Value::Decimal(Decimal::new(1234, 2)),
            Value::String("hello".to_string()),
            Value::Date(Date::constant(2026, 5, 1)),
        ])
    );
    drop(types_result);

    // Unity Catalog metadata inspection
    let metadata = connection.metadata().await?;
    let catalog = metadata
        .current_catalog()
        .ok_or("missing current catalog")?;
    assert_eq!(catalog.name(), "demo");
    let schema = catalog.current_schema().ok_or("missing current schema")?;
    assert_eq!(schema.name(), "analytics");
    let users = schema.get("users").ok_or("missing users table")?;
    assert_eq!(users.columns().count(), 4);

    // Error path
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
