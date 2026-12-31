#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use aws_config::Region;
use aws_credential_types::Credentials;
use aws_sdk_s3::Client;
use rsql_driver::{ConnectionExt, Driver, DriverManager, Error, QueryResultExt, Result, Value};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use testcontainers_modules::minio::MinIO;
use testcontainers_modules::testcontainers::core::Mount;
use testcontainers_modules::testcontainers::runners::AsyncRunner;
use testcontainers_modules::testcontainers::{ContainerAsync, ImageExt};
use tracing_subscriber::EnvFilter;

static HOST: &str = "localhost";
static BUCKET: &str = "test-bucket";
static ACCESS_KEY_ID: &str = "minioadmin";
static SECRET_ACCESS_KEY: &str = "minioadmin";
static REGION: &str = "us-east-1";

#[tokio::test(flavor = "multi_thread")]
async fn test_s3_driver_minio() -> Result<()> {
    if env::var("CI").unwrap_or_default() == "true" && env::consts::OS != "linux" {
        eprintln!("Skipping CI test on non-linux platform");
        return Ok(());
    }

    DriverManager::add(Arc::new(rsql_driver_csv::Driver))?;
    let aws_config_directive = "aws_config=trace"
        .parse()
        .map_err(|error| Error::io(format!("Invalid tracing directive: {error}")))?;
    let s3_directive = "aws_sdk_s3=trace"
        .parse()
        .map_err(|error| Error::io(format!("Invalid tracing directive: {error}")))?;
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::new("trace")
                .add_directive(aws_config_directive)
                .add_directive(s3_directive),
        )
        .with_test_writer()
        .compact()
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    // The original MinIO repositories no longer allow anonymous pulls.
    let minio = MinIO::default()
        .with_name("quay.io/thanos/minio")
        .with_tag("RELEASE.2025-09-07T16-13-09Z")
        // Keep the small fixture independent of Docker's disk free-space threshold.
        .with_mount(Mount::tmpfs_mount("/data").with_size("2g"));
    let container = minio
        .start()
        .await
        .map_err(|error| Error::io(format!("{error:?}")))?;
    let database_url = upload_test_file(&container).await?;

    let driver = rsql_driver_s3::Driver;
    let mut connection = driver.connect(database_url.as_str()).await?;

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

async fn upload_test_file(container: &ContainerAsync<MinIO>) -> Result<String> {
    let port = container
        .get_host_port_ipv4(9000)
        .await
        .map_err(|error| Error::io(format!("{error:?}")))?;
    let file_name = "users.csv";
    let endpoint_url = format!("http://{HOST}:{port}");
    let credentials = Credentials::from_keys(ACCESS_KEY_ID, SECRET_ACCESS_KEY, None);

    let config = aws_sdk_s3::config::Builder::default()
        .region(Region::new(REGION))
        .credentials_provider(credentials)
        .endpoint_url(&endpoint_url)
        .force_path_style(true)
        .build();
    let client = Client::from_conf(config);

    client
        .create_bucket()
        .bucket(BUCKET)
        .send()
        .await
        .map_err(|error| Error::io(format!("{error:?}")))?;

    let crate_directory = env!("CARGO_MANIFEST_DIR");
    let file_path = PathBuf::from(crate_directory)
        .join("..")
        .join("..")
        .join("datasets")
        .join(file_name);
    let buffer = fs::read(file_path)?;

    client
        .put_object()
        .bucket(BUCKET)
        .key(file_name)
        .body(buffer.into())
        .send()
        .await
        .map_err(|error| Error::io(format!("{error:?}")))?;

    let database_url = format!(
        "s3://{ACCESS_KEY_ID}:{SECRET_ACCESS_KEY}@{HOST}:{port}/{BUCKET}/{file_name}?region={REGION}&scheme=http&force_path_style=true&allow_private_ips=true",
    );
    Ok(database_url)
}
