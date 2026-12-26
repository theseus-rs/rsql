#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use rsql_driver::{
    ColumnData, ConnectionExt, Driver, QueryResult, QueryResultExt, Result, RowExt, StrColumn,
    TypedConnection, TypedConnectionExt, TypedDriver, Value,
};
use rsql_driver_test_utils::dataset_url;

fn database_url() -> String {
    dataset_url("parquet", "users.parquet")
}

#[tokio::test(flavor = "multi_thread")]
async fn test_driver_connect() -> Result<()> {
    let database_url = database_url();
    let driver = rsql_driver_parquet::Driver;
    let mut connection = Driver::connect(&driver, &database_url).await?;
    assert_eq!(database_url, connection.url());
    connection.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_driver_missing_file_fails_in_connect() {
    let driver = rsql_driver_parquet::Driver;
    let result = Driver::connect(&driver, "parquet:///nonexistent_rsql_test_file.parquet").await;
    assert!(result.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn test_typed_driver_columnar_and_metadata() -> Result<()> {
    let database_url = database_url();
    let driver = rsql_driver_parquet::Driver;
    let mut connection = TypedDriver::connect(&driver, &database_url).await?;

    // Lazy metadata via collect_schema()
    let metadata = TypedConnection::metadata(&mut connection).await?;
    let table = metadata
        .current_catalog_schema()
        .expect("schema")
        .get("users")
        .expect("users table");
    assert_eq!(table.columns().len(), 2);

    // Zero-copy typed row access with LIMIT pushdown
    let mut query_result = TypedConnectionExt::query(
        &mut connection,
        "SELECT id, name FROM users ORDER BY id LIMIT 1",
        &[],
    )
    .await?;
    let row = query_result.next().await?.expect("row");
    assert_eq!(row.get::<i64>(0)?, 1);
    assert_eq!(row.get::<&str>(1)?, "John Doe");
    assert!(query_result.next().await?.is_none());
    drop(query_result);

    // Zero-copy ColumnBatch fast-path
    let mut batch_result = TypedConnectionExt::query(
        &mut connection,
        "SELECT id, name FROM users ORDER BY id",
        &[],
    )
    .await?;
    assert_eq!(batch_result.schema().len(), 2);
    let batch = batch_result.next_batch().await?.expect("batch");
    assert_eq!(batch.num_rows(), 2);
    assert!(matches!(batch.column(0)?, ColumnData::I64 { values, .. } if values == [1, 2]));
    assert!(matches!(
        batch.column(1)?,
        ColumnData::Str(StrColumn::Dynamic(col))
            if col.get(0) == Some("John Doe") && col.get(1) == Some("Jane Smith")
    ));
    drop(batch_result);

    TypedConnection::close(&mut connection).await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_connection_interface() -> Result<()> {
    let database_url = database_url();
    let driver = rsql_driver_parquet::Driver;
    let mut connection = Driver::connect(&driver, &database_url).await?;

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
