#![cfg_attr(
    target_os = "linux",
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

#[cfg(target_os = "linux")]
use rsql_driver::{ConnectionExt, Driver, QueryResultExt, Value};
#[cfg(target_os = "linux")]
use testcontainers::runners::AsyncRunner;

#[cfg(target_os = "linux")]
type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_redshift_driver() -> Result {
    let image = testcontainers::ContainerRequest::from(
        testcontainers_modules::postgres::Postgres::default(),
    );
    let container = image.start().await?;
    let port = container.get_host_port_ipv4(5432).await?;

    let database_url = format!("redshift://postgres:postgres@localhost:{port}/postgres");
    let mut connection = rsql_driver_redshift::Driver
        .connect(database_url.as_str())
        .await?;
    assert_eq!(database_url, connection.url());

    let mut query_result = connection.query("SELECT 'foo'::TEXT", ()).await?;
    let row = query_result.next().await?.ok_or("no row")?;
    let value = row.get_ref(0)?.into_owned();

    assert_eq!(value, Value::String("foo".to_string()));

    container.stop().await?;
    container.rm().await?;
    Ok(())
}
