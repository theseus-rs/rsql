#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use rsql_driver::{ConnectionExt, Driver, DriverManager, QueryResultExt, Result, Value};
use rsql_driver_test_utils::dataset_url;
use std::sync::Arc;

fn database_url() -> String {
    dataset_url("brotli", "users.csv.br")
}

#[tokio::test(flavor = "multi_thread")]
async fn test_driver_connect() -> Result<()> {
    DriverManager::add(Arc::new(rsql_driver_csv::Driver))?;
    let database_url = database_url();
    let driver = rsql_driver_brotli::Driver;
    let mut connection = driver.connect(&database_url).await?;
    assert!(connection.url().contains("separator=%2C"));
    connection.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_connection_interface() -> Result<()> {
    DriverManager::add(Arc::new(rsql_driver_csv::Driver))?;
    let database_url = database_url();
    let driver = rsql_driver_brotli::Driver;
    let mut connection = driver.connect(&database_url).await?;

    let mut query_result = connection
        .query("SELECT id, name FROM users ORDER BY id", &[])
        .await?;

    let cols: Vec<&str> = query_result.schema().column_names().collect();
    assert_eq!(cols, vec!["id", "name"]);
    assert_eq!(
        query_result
            .next()
            .await?
            .map(rsql_driver::Row::to_owned_values)
            .transpose()?,
        Some(vec![Value::I64(1), Value::String("John Doe".to_string())])
    );
    assert_eq!(
        query_result
            .next()
            .await?
            .map(rsql_driver::Row::to_owned_values)
            .transpose()?,
        Some(vec![Value::I64(2), Value::String("Jane Smith".to_string())])
    );
    assert!(query_result.next().await?.is_none());
    drop(query_result);

    connection.close().await?;
    Ok(())
}
