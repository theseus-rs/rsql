#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use rsql_driver::{ConnectionExt, Driver, DriverManager, QueryResultExt, Result, Value};
use std::sync::Arc;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const USERS_CSV: &str = "id,name\n1,John Doe\n2,Jane Smith\n";

async fn mock_database_url() -> (MockServer, String) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/users.csv"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/csv")
                .set_body_string(USERS_CSV),
        )
        .mount(&server)
        .await;
    let database_url = format!("{}/users.csv?allow_private_ips=true", server.uri());
    (server, database_url)
}

#[tokio::test(flavor = "multi_thread")]
async fn test_driver_connect() -> Result<()> {
    DriverManager::add(Arc::new(rsql_driver_csv::Driver))?;
    let (_server, database_url) = mock_database_url().await;
    // The https driver rejects plain http:// URLs.
    let driver = rsql_driver_https::Driver;
    assert!(driver.connect(&database_url).await.is_err());

    // The shared HTTP connection path connects cleanly with allow_private_ips=true.
    let mut connection = rsql_driver_https::connect_http(&database_url).await?;
    assert!(connection.url().contains("separator=%2C"));
    connection.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn test_connection_interface() -> Result<()> {
    DriverManager::add(Arc::new(rsql_driver_csv::Driver))?;
    let (_server, database_url) = mock_database_url().await;
    let mut connection = rsql_driver_https::connect_http(&database_url).await?;

    let mut query_result = connection
        .query("SELECT id, name FROM users ORDER BY id", ())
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
