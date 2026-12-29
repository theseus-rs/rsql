#![cfg_attr(
    target_os = "linux",
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

#[cfg(target_os = "linux")]
use rsql_driver::{ConnectionExt, DriverManager, QueryResultExt, Row, Value};
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use testcontainers::{ImageExt, core::IntoContainerPort, runners::AsyncRunner};

#[cfg(target_os = "linux")]
const SCYLLADB_PORT: u16 = 9042;

#[cfg(target_os = "linux")]
#[expect(
    clippy::too_many_lines,
    reason = "integration test exercises keyspace setup, round-trip query, and metadata inspection"
)]
// Scylla advertises its CQL address during topology discovery. Keep the advertised address
// aligned with the host mapping so the driver does not switch to a container-only endpoint.
#[tokio::test]
async fn scylladb_driver_round_trip_and_metadata() -> anyhow::Result<()> {
    let container = testcontainers_modules::scylladb::ScyllaDB::default()
        .with_cmd([
            "--smp",
            "1",
            "--memory",
            "1G",
            "--overprovisioned",
            "1",
            "--broadcast-rpc-address",
            "127.0.0.1",
        ])
        .with_mapped_port(SCYLLADB_PORT, SCYLLADB_PORT.tcp())
        .start()
        .await?;
    let url = format!("scylladb://127.0.0.1:{SCYLLADB_PORT}");

    DriverManager::add(Arc::new(rsql_driver_scylladb::Driver))?;
    let mut connection = DriverManager::connect(&url).await?;
    assert_eq!(connection.url(), url);
    assert!(connection.is_healthy().await);

    // Prepare before USE exercises the no-keyspace cache key branch.
    let sys_stmt = connection.prepare("SELECT key FROM system.local").await?;
    assert_eq!(
        sys_stmt.schema().column_names().collect::<Vec<_>>(),
        ["key"]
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
            "CREATE TABLE users (tenant int, id int, name text, active boolean, tags list<text>, PRIMARY KEY (tenant, id))",
            (),
        )
        .await?;
    connection
        .execute("CREATE INDEX users_name_idx ON users (name)", ())
        .await?;
    connection
        .execute(
            "CREATE MATERIALIZED VIEW users_by_name AS SELECT * FROM users WHERE name IS NOT NULL AND tenant IS NOT NULL AND id IS NOT NULL PRIMARY KEY (name, tenant, id)",
            (),
        )
        .await?;

    let tags = Value::Array(vec![
        Value::String("admin".to_string()),
        Value::String("active".to_string()),
    ]);
    let affected = connection
        .execute(
            "INSERT INTO users (tenant, id, name, active, tags) VALUES (?, ?, ?, ?, ?)",
            (1i32, 7i32, "Alice", true, &tags),
        )
        .await?;
    assert_eq!(affected, 0);
    let _ = connection
        .execute(
            "INSERT INTO users (tenant, id, name, active, tags) VALUES (?, ?, ?, ?, ?)",
            (1i32, 8i32, "Bob", false, &tags),
        )
        .await?;
    let mut result = connection
        .query(
            "SELECT name, active, tags FROM users WHERE tenant = ?",
            (1i32,),
        )
        .await?;
    let columns: Vec<&str> = result.schema().column_names().collect();
    assert_eq!(columns, ["name", "active", "tags"]);
    let row = result.next().await?.map(Row::to_owned_values).transpose()?;
    assert_eq!(
        row,
        Some(vec![
            Value::String("Alice".to_string()),
            Value::Bool(true),
            tags.clone(),
        ])
    );
    let row2 = result.next().await?.map(Row::to_owned_values).transpose()?;
    assert_eq!(
        row2,
        Some(vec![
            Value::String("Bob".to_string()),
            Value::Bool(false),
            tags.clone(),
        ])
    );
    assert!(result.next().await?.is_none());
    drop(result);

    exercise_scylladb_prepared_statements(&mut *connection, &tags).await?;

    let metadata = connection.metadata().await?;
    let catalog = metadata
        .current_catalog()
        .ok_or_else(|| anyhow::anyhow!("missing ScyllaDB catalog"))?;
    let schema = catalog
        .current_schema()
        .ok_or_else(|| anyhow::anyhow!("USE did not select rsql_test"))?;
    assert_eq!(schema.name(), "rsql_test");
    assert!(schema.get_view("users_by_name").is_some());

    let users = schema
        .get("users")
        .ok_or_else(|| anyhow::anyhow!("missing users table"))?;
    assert_eq!(
        users
            .primary_key()
            .ok_or_else(|| anyhow::anyhow!("missing primary key"))?
            .columns(),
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

    // Exercise CQL error paths on execute_refs and query_refs (USE invalid keyspace last,
    // because Scylla's session retains the invalid keyspace for subsequent pool reconnects).
    assert!(
        connection
            .execute_refs("USE rsql_test", &[rsql_driver::ValueRef::I32(1)])
            .await
            .is_err()
    );
    assert!(connection.execute("INVALID CQL SYNTAX", ()).await.is_err());
    assert!(
        connection
            .execute("SELECT * FROM nonexistent_tbl WHERE id = ?", (1i32,))
            .await
            .is_err()
    );
    assert!(
        connection
            .query("SELECT * FROM nonexistent_tbl", ())
            .await
            .is_err()
    );
    assert!(
        connection
            .query("SELECT * FROM nonexistent_tbl WHERE id = ?", (1i32,))
            .await
            .is_err()
    );
    assert!(
        connection
            .execute("USE no_such_keyspace_xyz", ())
            .await
            .is_err()
    );

    connection.close().await?;
    assert!(!connection.is_healthy().await);
    assert!(
        connection
            .execute("SELECT key FROM system.local", ())
            .await
            .is_err()
    );
    assert!(
        connection
            .query("SELECT key FROM system.local", ())
            .await
            .is_err()
    );
    assert!(
        connection
            .prepare("SELECT key FROM system.local")
            .await
            .is_err()
    );
    container.stop().await?;
    container.rm().await?;
    Ok(())
}

#[cfg(target_os = "linux")]
async fn exercise_scylladb_prepared_statements(
    connection: &mut dyn rsql_driver::Connection,
    tags: &Value,
) -> anyhow::Result<()> {
    let ins_stmt = connection
        .prepare("INSERT INTO users (tenant, id, name, active, tags) VALUES (?, ?, ?, ?, ?)")
        .await?;
    assert_eq!(
        connection
            .execute_prepared(&ins_stmt, (1i32, 9i32, "Carol", true, tags))
            .await?,
        0
    );

    let sel_stmt = connection
        .prepare("SELECT name, active, tags FROM users WHERE tenant = ?")
        .await?;
    assert_eq!(
        sel_stmt.schema().column_names().collect::<Vec<_>>(),
        ["name", "active", "tags"]
    );
    let mut pqr = connection.query_prepared(&sel_stmt, (1i32,)).await?;
    let mut count = 0usize;
    while pqr.next().await?.is_some() {
        count += 1;
    }
    assert_eq!(count, 3);
    drop(pqr);

    let use_stmt = rsql_driver::Statement::new("USE rsql_test", rsql_driver::ResultSchema::empty());
    assert_eq!(connection.execute_prepared_refs(&use_stmt, &[]).await?, 0);
    assert!(
        connection
            .execute_prepared_refs(&use_stmt, &[rsql_driver::ValueRef::I32(1)])
            .await
            .is_err()
    );
    // Partition key columns cannot be NULL on INSERT in CQL, exercising prepared execution error
    // mapping without poisoning the Scylla session's keyspace state.
    assert!(
        connection
            .execute_prepared_refs(
                &ins_stmt,
                &[
                    rsql_driver::ValueRef::Null,
                    rsql_driver::ValueRef::I32(10),
                    rsql_driver::ValueRef::Str("NullTenant"),
                    rsql_driver::ValueRef::Bool(false),
                    rsql_driver::ValueRef::Null,
                ],
            )
            .await
            .is_err()
    );
    Ok(())
}
