// The SQL Server container image used by these tests is only available for x86-64.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]
#![cfg_attr(
    target_os = "linux",
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

#[cfg(target_os = "linux")]
use indoc::indoc;
#[cfg(target_os = "linux")]
use jiff::civil;
#[cfg(target_os = "linux")]
use rsql_driver::{Connection, ConnectionExt, Driver, QueryResultExt, Row, Value};
#[cfg(target_os = "linux")]
use std::str::FromStr;
#[cfg(target_os = "linux")]
use testcontainers::ContainerRequest;
#[cfg(target_os = "linux")]
use testcontainers::runners::AsyncRunner;
#[cfg(target_os = "linux")]
use testcontainers_modules::mssql_server::MssqlServer;

#[cfg(target_os = "linux")]
const PASSWORD: &str = "Password42!";

#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_sqlserver_driver() -> anyhow::Result<()> {
    let image = ContainerRequest::from(
        MssqlServer::default()
            .with_accept_eula()
            .with_sa_password(PASSWORD),
    );
    let container = image.start().await?;
    let port = container.get_host_port_ipv4(1433).await?;
    let database_url =
        format!("sqlserver://sa:{PASSWORD}@127.0.0.1:{port}?TrustServerCertificate=true");
    let mut connection = rsql_driver_sqlserver::Driver
        .connect(database_url.as_str())
        .await?;
    assert_eq!(database_url, connection.url());

    test_connection_interface(&mut *connection).await?;
    test_data_types(&mut *connection).await?;
    test_typed_connection_and_params(&database_url).await?;
    test_sqlserver_transactions(&database_url).await?;

    container.stop().await?;
    container.rm().await?;
    Ok(())
}

#[cfg(target_os = "linux")]
async fn test_sqlserver_transactions(database_url: &str) -> anyhow::Result<()> {
    use rsql_driver::{
        TransactionExt, TypedConnection, TypedConnectionExt, TypedDriver, TypedTransactionExt,
    };

    let mut conn = TypedDriver::connect(&rsql_driver_sqlserver::Driver, database_url).await?;
    let _ = conn
        .execute(
            "CREATE TABLE tx_items (id INT PRIMARY KEY, name VARCHAR(50))",
            (),
        )
        .await?;

    test_sqlserver_tx_commit_and_savepoint(&mut conn).await?;

    // Explicit rollback via dyn Transaction
    let mut dtx = conn.begin().await?;
    let _ = dtx
        .execute(
            "INSERT INTO tx_items (id, name) VALUES (?, ?)",
            (3i32, "rb"),
        )
        .await?;
    dtx.rollback().await?;
    assert!(!conn.is_dirty());

    // Drop uncommitted transaction -> dirty -> reset rolls back via @@TRANCOUNT
    let mut dropped_tx = conn.begin_transaction().await?;
    let _ = dropped_tx
        .execute(
            "INSERT INTO tx_items (id, name) VALUES (?, ?)",
            (4i32, "drop"),
        )
        .await?;
    drop(dropped_tx);
    assert!(conn.is_dirty());
    conn.mark_dirty();
    conn.reset().await?;
    assert!(!conn.is_dirty());

    let rows: Vec<(i32, String)> = conn
        .query_as("SELECT id, name FROM tx_items ORDER BY id", ())
        .await?;
    assert_eq!(rows, vec![(1, "committed".to_string())]);
    conn.close().await?;
    Ok(())
}

#[cfg(target_os = "linux")]
async fn test_sqlserver_tx_commit_and_savepoint(
    conn: &mut rsql_driver_sqlserver::Connection,
) -> anyhow::Result<()> {
    use rsql_driver::{TypedConnection, TypedTransaction, TypedTransactionExt};

    let mut tx = conn.begin_transaction().await?;
    let ins_stmt = tx
        .prepare("INSERT INTO tx_items (id, name) VALUES (?, ?)")
        .await?;
    assert_eq!(
        tx.execute_prepared(&ins_stmt, (1i32, "committed")).await?,
        1
    );

    let sel_stmt = tx.prepare("SELECT name FROM tx_items WHERE id = ?").await?;
    let mut pqr = tx.query_prepared(&sel_stmt, (1i32,)).await?;
    assert_eq!(
        pqr.next()
            .await?
            .ok_or_else(|| anyhow::anyhow!("row"))?
            .get_str(0)?,
        Some("committed")
    );
    drop(pqr);

    tx.savepoint("sp1").await?;
    let _ = tx
        .execute(
            "INSERT INTO tx_items (id, name) VALUES (?, ?)",
            (2i32, "sp"),
        )
        .await?;
    tx.rollback_to_savepoint("sp1").await?;
    tx.release_savepoint("sp1").await?;
    assert!(tx.savepoint("").await.is_err());
    assert!(tx.rollback_to_savepoint("").await.is_err());
    assert!(tx.release_savepoint("").await.is_err());
    let count: (i32,) = tx.query_one_as("SELECT COUNT(*) FROM tx_items", ()).await?;
    assert_eq!(count, (1,));
    tx.commit().await?;
    assert!(!conn.is_dirty());
    Ok(())
}

#[cfg(target_os = "linux")]
async fn test_typed_connection_and_params(database_url: &str) -> anyhow::Result<()> {
    use rsql_driver::{TypedConnection, TypedDriver, TypedQueryResult, ValueRef};

    let mut typed_conn = TypedDriver::connect(&rsql_driver_sqlserver::Driver, database_url).await?;
    let affected = typed_conn
        .execute_refs(
            "INSERT INTO person (id, name) VALUES (@P1, @P2)",
            &[ValueRef::I32(2), ValueRef::Str("bar")],
        )
        .await?;
    assert_eq!(affected, 1);

    let mut qr = typed_conn
        .query_refs(
            "SELECT id, name FROM person WHERE id = @P1",
            &[ValueRef::I32(2)],
        )
        .await?;
    assert!(qr.current_typed_row().is_none());
    let row = qr.next().await?.ok_or_else(|| anyhow::anyhow!("row"))?;
    assert_eq!(row.get_i32(0)?, Some(2));
    assert_eq!(row.get_str(1)?, Some("bar"));
    assert!(qr.current_typed_row().is_some());
    assert!(qr.next().await?.is_none());
    drop(qr);

    assert!(
        typed_conn
            .execute_refs("INVALID SQL SYNTAX", &[])
            .await
            .is_err()
    );
    assert!(
        typed_conn
            .query_refs("SELECT * FROM nonexistent_sqlserver_tbl", &[])
            .await
            .is_err()
    );
    typed_conn.close().await?;
    Ok(())
}

#[cfg(target_os = "linux")]
async fn test_connection_interface(connection: &mut dyn Connection) -> anyhow::Result<()> {
    let _ = connection
        .execute("CREATE TABLE person (id INT, name VARCHAR(20))", ())
        .await?;

    let rows = connection
        .execute("INSERT INTO person (id, name) VALUES (1, 'foo')", ())
        .await?;
    assert_eq!(rows, 1);

    let mut query_result = connection.query("SELECT id, name FROM person", ()).await?;
    let columns: Vec<&str> = query_result.schema().column_names().collect();
    assert_eq!(columns, vec!["id", "name"]);
    let row = query_result
        .next()
        .await?
        .map(Row::to_owned_values)
        .transpose()?;
    assert_eq!(
        row,
        Some(vec![Value::I32(1), Value::String("foo".to_string())])
    );
    assert!(query_result.next().await?.is_none());
    drop(query_result);

    let metadata = connection.metadata().await?;
    let catalog = metadata
        .current_catalog()
        .ok_or_else(|| anyhow::anyhow!("catalog"))?;
    let schema = catalog
        .current_schema()
        .ok_or_else(|| anyhow::anyhow!("schema"))?;
    assert!(schema.tables().any(|table| table.name() == "person"));

    Ok(())
}

#[cfg(target_os = "linux")]
async fn test_data_types(connection: &mut dyn Connection) -> anyhow::Result<()> {
    let sql = indoc! {r"
        CREATE TABLE data_types (
            nchar_type NCHAR(1),
            char_type CHAR(1),
            nvarchar_type NVARCHAR(50),
            varchar_type VARCHAR(50),
            ntext_type NTEXT,
            text_type TEXT,
            binary_type BINARY(1),
            varbinary_type VARBINARY(1),
            tinyint_type TINYINT,
            smallint_type SMALLINT,
            int_type INT,
            bigint_type BIGINT,
            float24_type FLOAT(24),
            float53_type FLOAT(53),
            bit_type BIT,
            decimal_type DECIMAL(5,2),
            date_type DATE,
            time_type TIME,
            datetime_type DATETIME
        )
    "};
    let _ = connection.execute(sql, ()).await?;

    let sql = indoc! {r"
        INSERT INTO data_types (
            nchar_type, char_type, nvarchar_type, varchar_type, ntext_type, text_type,
            binary_type, varbinary_type,
            tinyint_type, smallint_type, int_type, bigint_type,
            float24_type, float53_type, bit_type, decimal_type,
            date_type, time_type, datetime_type
        ) VALUES (
             'a', 'a', 'foo', 'foo', 'foo', 'foo',
             CAST(42 AS BINARY(1)), CAST(42 AS VARBINARY(1)),
             127, 32767, 2147483647, 9223372036854775807,
             123.45, 123.0, 1, 123.0,
             '2022-01-01', '14:30:00', '2022-01-01 14:30:00'
         )
    "};
    let _ = connection.execute(sql, ()).await?;

    let sql = indoc! {r"
        SELECT nchar_type, char_type, nvarchar_type, varchar_type, ntext_type, text_type,
               binary_type, varbinary_type,
               tinyint_type, smallint_type, int_type, bigint_type,
               float24_type, float53_type, bit_type, decimal_type,
               date_type, time_type, datetime_type
          FROM data_types
    "};
    let mut query_result = connection.query(sql, ()).await?;
    let row = query_result
        .next()
        .await?
        .map(Row::to_owned_values)
        .transpose()?;
    assert_eq!(
        row,
        Some(vec![
            Value::String("a".to_string()),
            Value::String("a".to_string()),
            Value::String("foo".to_string()),
            Value::String("foo".to_string()),
            Value::String("foo".to_string()),
            Value::String("foo".to_string()),
            Value::Bytes(vec![42u8]),
            Value::Bytes(vec![42u8]),
            Value::U8(127),
            Value::I16(32_767),
            Value::I32(2_147_483_647),
            Value::I64(9_223_372_036_854_775_807),
            Value::F32(123.45),
            Value::F64(123.0),
            Value::Bool(true),
            Value::Decimal(rust_decimal::Decimal::from_str("123.00")?),
            Value::Date(civil::date(2022, 1, 1)),
            Value::Time(civil::time(14, 30, 0, 0)),
            Value::DateTime(civil::datetime(2022, 1, 1, 14, 30, 0, 0))
        ])
    );
    assert!(query_result.next().await?.is_none());

    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn test_sqlserver_metadata() -> anyhow::Result<()> {
    let image = ContainerRequest::from(
        MssqlServer::default()
            .with_accept_eula()
            .with_sa_password(PASSWORD),
    );
    let container = image.start().await?;
    let port = container.get_host_port_ipv4(1433).await?;
    let database_url =
        format!("sqlserver://sa:{PASSWORD}@127.0.0.1:{port}?TrustServerCertificate=true");
    let mut connection = rsql_driver_sqlserver::Driver
        .connect(database_url.as_str())
        .await?;

    test_schema(&mut *connection).await?;

    container.stop().await?;
    container.rm().await?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::cognitive_complexity,
    reason = "integration test asserts tables, columns, primary keys, indexes, and foreign keys"
)]
async fn test_schema(connection: &mut dyn Connection) -> anyhow::Result<()> {
    let _ = connection
        .execute(
            "CREATE TABLE contacts (id INT PRIMARY KEY, email VARCHAR(20))",
            (),
        )
        .await?;
    let _ = connection
        .execute(
            "CREATE TABLE users (id INT PRIMARY KEY, email VARCHAR(20))",
            (),
        )
        .await?;

    let metadata = connection.metadata().await?;
    let catalog = metadata
        .current_catalog()
        .ok_or_else(|| anyhow::anyhow!("catalog"))?;
    let schema = catalog
        .current_schema()
        .ok_or_else(|| anyhow::anyhow!("schema"))?;

    let contacts_table = schema
        .get("contacts")
        .ok_or_else(|| anyhow::anyhow!("contacts table"))?;
    assert_eq!(contacts_table.name(), "contacts");
    assert_eq!(contacts_table.columns().len(), 2);
    let id_column = contacts_table
        .get_column("id")
        .ok_or_else(|| anyhow::anyhow!("id column"))?;
    assert_eq!(id_column.name(), "id");
    assert_eq!(id_column.data_type(), "int");
    assert!(id_column.not_null());
    assert_eq!(id_column.default(), None);
    let email_column = contacts_table
        .get_column("email")
        .ok_or_else(|| anyhow::anyhow!("email column"))?;
    assert_eq!(email_column.name(), "email");
    assert_eq!(email_column.data_type(), "varchar(20)");
    assert!(!email_column.not_null());
    assert_eq!(email_column.default(), None);

    let contacts_indexes = contacts_table
        .indexes()
        .map(rsql_driver::Index::name)
        .collect::<Vec<_>>();
    assert!(
        contacts_indexes
            .first()
            .is_some_and(|index| index.contains("PK__contacts__"))
    );

    let users_table = schema
        .get("users")
        .ok_or_else(|| anyhow::anyhow!("users table"))?;
    assert_eq!(users_table.name(), "users");
    assert_eq!(users_table.columns().len(), 2);
    let id_column = users_table
        .get_column("id")
        .ok_or_else(|| anyhow::anyhow!("id column"))?;
    assert_eq!(id_column.name(), "id");
    assert_eq!(id_column.data_type(), "int");
    assert!(id_column.not_null());
    assert_eq!(id_column.default(), None);
    let email_column = users_table
        .get_column("email")
        .ok_or_else(|| anyhow::anyhow!("email column"))?;
    assert_eq!(email_column.name(), "email");
    assert_eq!(email_column.data_type(), "varchar(20)");
    assert!(!email_column.not_null());
    assert_eq!(email_column.default(), None);

    let user_indexes = users_table
        .indexes()
        .map(rsql_driver::Index::name)
        .collect::<Vec<_>>();
    assert!(
        user_indexes
            .first()
            .is_some_and(|index| index.contains("PK__users__"))
    );

    Ok(())
}
