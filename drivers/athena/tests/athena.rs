#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use aws_config::BehaviorVersion;
use aws_credential_types::Credentials;
use aws_sdk_athena::Client;
use aws_sdk_athena::config::Region;
use aws_sdk_athena::types::DataCatalogType;
use jiff::civil::{Date, DateTime};
use rsql_driver::{ConnectionExt, DriverManager, QueryResultExt, Row, Value};
use rust_decimal::Decimal;
use serde_json::json;
use std::env;
use std::sync::Arc;
use std::time::Duration;
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{GenericImage, ImageExt};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[expect(
    clippy::too_many_lines,
    reason = "integration test exercises Moto Athena container setup, query execution, types, and metadata"
)]
#[tokio::test]
async fn athena_driver_round_trip_types_and_metadata() -> Result {
    if env::var("CI").unwrap_or_default() == "true" && env::consts::OS != "linux" {
        eprintln!("Skipping CI test on non-linux platform");
        return Ok(());
    }

    let container = GenericImage::new("motoserver/moto", "latest")
        .with_exposed_port(5000.tcp())
        .with_wait_for(WaitFor::message_on_either_std("Running on"))
        .with_startup_timeout(Duration::from_secs(120))
        .start()
        .await?;
    let port = container.get_host_port_ipv4(5000).await?;
    let endpoint = format!("http://127.0.0.1:{port}");

    // Register AwsDataCatalog via AWS SDK against Moto
    let sdk_config = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new("us-east-1"))
        .credentials_provider(Credentials::from_keys("test", "test", None))
        .endpoint_url(&endpoint)
        .load()
        .await;
    let admin_client = Client::new(&sdk_config);
    let _ = admin_client
        .create_data_catalog()
        .name("AwsDataCatalog")
        .r#type(DataCatalogType::Glue)
        .description("Default catalog")
        .send()
        .await?;

    // Seed typed Athena query results via Moto's static Athena result endpoint
    let http = reqwest::Client::new();
    http.post(format!("{endpoint}/moto-api/static/athena/query-results"))
        .json(&json!({
            "results": [{
                "rows": [
                    {
                        "Data": [
                            {"VarCharValue": "id"},
                            {"VarCharValue": "name"},
                            {"VarCharValue": "active"},
                            {"VarCharValue": "score"},
                            {"VarCharValue": "amount"},
                            {"VarCharValue": "created_date"},
                            {"VarCharValue": "updated_at"},
                            {"VarCharValue": "payload"},
                            {"VarCharValue": "note"}
                        ]
                    },
                    {
                        "Data": [
                            {"VarCharValue": "1"},
                            {"VarCharValue": "Alice"},
                            {"VarCharValue": "true"},
                            {"VarCharValue": "9.5"},
                            {"VarCharValue": "12.34"},
                            {"VarCharValue": "2026-05-01"},
                            {"VarCharValue": "2026-05-01 12:30:45"},
                            {"VarCharValue": "de ad be ef"},
                            {}
                        ]
                    },
                    {
                        "Data": [
                            {"VarCharValue": "2"},
                            {"VarCharValue": "Bob"},
                            {"VarCharValue": "false"},
                            {"VarCharValue": "7.25"},
                            {"VarCharValue": "99.95"},
                            {"VarCharValue": "2026-06-15"},
                            {"VarCharValue": "2026-06-15 08:00:00"},
                            {"VarCharValue": "ca fe"},
                            {"VarCharValue": "vip"}
                        ]
                    }
                ],
                "column_info": [
                    {"Name": "id", "Type": "bigint"},
                    {"Name": "name", "Type": "varchar"},
                    {"Name": "active", "Type": "boolean"},
                    {"Name": "score", "Type": "double"},
                    {"Name": "amount", "Type": "decimal"},
                    {"Name": "created_date", "Type": "date"},
                    {"Name": "updated_at", "Type": "timestamp"},
                    {"Name": "payload", "Type": "varbinary"},
                    {"Name": "note", "Type": "varchar"}
                ]
            }]
        }))
        .send()
        .await?
        .error_for_status()?;

    let url = format!(
        "athena://test:test@127.0.0.1:{port}/default?region=us-east-1&scheme=http&catalog=AwsDataCatalog&output_location=s3://rsql-test/results/"
    );
    DriverManager::add(Arc::new(rsql_driver_athena::Driver))?;
    let mut connection = DriverManager::connect(&url).await?;
    assert_eq!(connection.url(), url);

    let mut result = connection
        .query("SELECT * FROM users WHERE id >= ?", (1i64,))
        .await?;
    assert_eq!(
        result.schema().column_names().collect::<Vec<_>>(),
        vec![
            "id",
            "name",
            "active",
            "score",
            "amount",
            "created_date",
            "updated_at",
            "payload",
            "note",
        ]
    );
    let row1 = result.next().await?.map(Row::to_owned_values).transpose()?;
    assert_eq!(
        row1,
        Some(vec![
            Value::I64(1),
            Value::String("Alice".to_string()),
            Value::Bool(true),
            Value::F64(9.5),
            Value::Decimal(Decimal::new(1234, 2)),
            Value::Date(Date::constant(2026, 5, 1)),
            Value::DateTime(DateTime::constant(2026, 5, 1, 12, 30, 45, 0)),
            Value::Bytes(vec![0xde, 0xad, 0xbe, 0xef]),
            Value::Null,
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
            Value::Decimal(Decimal::new(9995, 2)),
            Value::Date(Date::constant(2026, 6, 15)),
            Value::DateTime(DateTime::constant(2026, 6, 15, 8, 0, 0, 0)),
            Value::Bytes(vec![0xca, 0xfe]),
            Value::String("vip".to_string()),
        ])
    );
    assert!(result.next().await?.is_none());
    drop(result);

    // Execute non-query statement
    let affected = connection
        .execute("CREATE DATABASE IF NOT EXISTS analytics", ())
        .await?;
    assert_eq!(affected, 0);

    // Metadata inspection (catalog + default database from Moto)
    let metadata = connection.metadata().await?;
    let catalog = metadata
        .current_catalog()
        .ok_or("missing current catalog")?;
    assert_eq!(catalog.name(), "AwsDataCatalog");
    let schema = catalog
        .current_schema()
        .ok_or("missing default database schema")?;
    assert_eq!(schema.name(), "default");

    connection.close().await?;
    container.stop().await?;
    container.rm().await?;
    Ok(())
}
