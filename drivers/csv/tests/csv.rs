#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use rsql_driver::{ConnectionExt, Driver, QueryResultExt, Result, Value};
use rsql_driver_test_utils::dataset_url;

fn database_url() -> String {
    dataset_url("csv", "users.csv")
}

#[tokio::test(flavor = "multi_thread")]
async fn test_driver_connect() -> Result<()> {
    let database_url = database_url();
    let driver = rsql_driver_csv::Driver;
    let mut connection = driver.connect(&database_url).await?;
    assert!(connection.url().contains("separator=%2C"));
    connection.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_connection_interface() -> Result<()> {
    let database_url = database_url();
    let driver = rsql_driver_csv::Driver;
    let mut connection = driver.connect(&database_url).await?;

    let mut query_result = connection
        .query("SELECT id, name FROM users ORDER BY id", &[])
        .await?;

    let columns: Vec<&str> = query_result.schema().column_names().collect();
    assert_eq!(columns, vec!["id", "name"]);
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

#[tokio::test(flavor = "multi_thread")]
async fn test_csv_metadata_and_missing_file() -> Result<()> {
    let database_url = database_url();
    let driver = rsql_driver_csv::Driver;
    let mut connection = driver.connect(&database_url).await?;

    let metadata = connection.metadata().await?;
    let table = metadata
        .current_catalog_schema()
        .expect("schema")
        .get("users")
        .expect("users table");
    assert_eq!(table.columns().len(), 2);
    assert_eq!(table.get_column("id").expect("id").data_type(), "i64");
    assert_eq!(table.get_column("name").expect("name").data_type(), "str");

    connection.close().await?;

    let missing = driver
        .connect("csv:///nonexistent_rsql_test_file.csv")
        .await;
    assert!(missing.is_err());
    Ok(())
}
