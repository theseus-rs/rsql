#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use rsql_driver::{
    ConnectionExt, DriverManager, QueryResultExt, Row, StatementMetadata, Value, ValueRef,
};
use std::env;
use std::sync::Arc;
use std::time::Duration;
use testcontainers::{ImageExt, core::IntoContainerPort, runners::AsyncRunner};

const CASSANDRA_PORT: u16 = 9142;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[expect(
    clippy::too_many_lines,
    reason = "integration test exercises keyspace setup, round-trip query, types, and metadata inspection"
)]
#[tokio::test]
async fn cassandra_driver_round_trip_and_metadata() -> Result {
    if env::var("CI").unwrap_or_default() == "true" && env::consts::OS != "linux" {
        eprintln!("Skipping CI test on non-linux platform");
        return Ok(());
    }

    // Cassandra advertises its CQL address and native_transport_port during topology discovery.
    // Align the advertised address and dedicated port (9142, avoiding port 9042 used by ScyllaDB
    // tests) with the host mapping so topology refresh connects to the mapped endpoint.
    let container = testcontainers_modules::cassandra::Cassandra::default()
        .with_env_var("CASSANDRA_BROADCAST_RPC_ADDRESS", "127.0.0.1")
        .with_cmd([
            "sh",
            "-c",
            "sed -i 's/^native_transport_port:.*/native_transport_port: 9142/' /etc/cassandra/cassandra.yaml && exec /usr/local/bin/docker-entrypoint.sh cassandra -f",
        ])
        .with_mapped_port(CASSANDRA_PORT, CASSANDRA_PORT.tcp())
        .with_startup_timeout(Duration::from_secs(120))
        .start()
        .await?;
    let url = format!("cassandra://127.0.0.1:{CASSANDRA_PORT}");

    DriverManager::add(Arc::new(rsql_driver_cassandra::Driver))?;
    let mut connection = DriverManager::connect(&url).await?;
    assert_eq!(connection.url(), url);
    assert!(format!("{connection:?}").contains("Connection"));
    assert_eq!(
        connection.parse_sql("SELECT * FROM users"),
        StatementMetadata::Query
    );
    assert_eq!(
        connection.parse_sql("INSERT INTO users (id) VALUES (1)"),
        StatementMetadata::DML
    );

    connection
        .execute(
            "CREATE KEYSPACE rsql_test WITH replication = {'class': 'SimpleStrategy', 'replication_factor': 1}",
            (),
        )
        .await?;
    connection.execute("USE rsql_test", ()).await?;
    connection
        .execute(
            "CREATE TABLE users (tenant int, id int, name text, active boolean, score double, tags list<text>, PRIMARY KEY (tenant, id))",
            (),
        )
        .await?;
    connection
        .execute("CREATE INDEX users_name_idx ON users (name)", ())
        .await?;

    let tags = Value::Array(vec![
        Value::String("admin".to_string()),
        Value::String("active".to_string()),
    ]);
    let affected = connection
        .execute(
            "INSERT INTO users (tenant, id, name, active, score, tags) VALUES (?, ?, ?, ?, ?, ?)",
            (1i32, 7i32, "Alice", true, 9.5f64, &tags),
        )
        .await?;
    assert_eq!(affected, 0);
    let _ = connection
        .execute(
            "INSERT INTO users (tenant, id, name, active, score, tags) VALUES (?, ?, ?, ?, ?, ?)",
            (1i32, 8i32, "Bob", false, 7.25f64, &tags),
        )
        .await?;

    let mut result = connection
        .query(
            "SELECT name, active, score, tags FROM users WHERE tenant = ?",
            (1i32,),
        )
        .await?;
    let columns: Vec<&str> = result.schema().column_names().collect();
    assert_eq!(columns, ["name", "active", "score", "tags"]);
    let row = result.next().await?.map(Row::to_owned_values).transpose()?;
    assert_eq!(
        row,
        Some(vec![
            Value::String("Alice".to_string()),
            Value::Bool(true),
            Value::F64(9.5),
            tags.clone(),
        ])
    );
    let row2 = result.next().await?.map(Row::to_owned_values).transpose()?;
    assert_eq!(
        row2,
        Some(vec![
            Value::String("Bob".to_string()),
            Value::Bool(false),
            Value::F64(7.25),
            tags,
        ])
    );
    assert!(result.next().await?.is_none());
    drop(result);

    let metadata = connection.metadata().await?;
    let catalog = metadata
        .current_catalog()
        .ok_or("missing Cassandra catalog")?;
    let schema = catalog
        .current_schema()
        .ok_or("USE did not select rsql_test")?;
    assert_eq!(schema.name(), "rsql_test");

    let users = schema.get("users").ok_or("missing users table")?;
    assert_eq!(
        users.primary_key().ok_or("missing primary key")?.columns(),
        ["tenant", "id"]
    );
    let indexes = users
        .indexes()
        .map(rsql_driver::Index::name)
        .collect::<Vec<_>>();
    assert!(indexes.contains(&"PRIMARY"));
    assert!(indexes.contains(&"users_name_idx"));
    assert_eq!(
        users.get_column("tags").map(rsql_driver::Column::data_type),
        Some("list<text>")
    );

    assert!(
        connection
            .execute_refs("USE rsql_test", &[ValueRef::I32(1)])
            .await
            .is_err()
    );
    assert!(connection.execute("INVALID CQL SYNTAX", ()).await.is_err());
    assert!(
        connection
            .query("SELECT * FROM nonexistent_tbl", ())
            .await
            .is_err()
    );

    connection.close().await?;
    container.stop().await?;
    container.rm().await?;
    Ok(())
}
