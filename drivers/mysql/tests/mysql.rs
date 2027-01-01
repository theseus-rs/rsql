#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use indoc::indoc;
use jiff::civil;
use rsql_driver::{Connection, ConnectionExt, Driver, QueryResult, QueryResultExt, Value};
use serde_json::json;
use std::str::FromStr;
use testcontainers::runners::AsyncRunner;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "requires Docker with Linux containers"
)]
async fn test_mysql_driver() -> Result {
    let image =
        testcontainers::ContainerRequest::from(testcontainers_modules::mysql::Mysql::default());
    let container = image.start().await?;
    let port = container.get_host_port_ipv4(3306).await?;

    let database_url = format!("mysql://root@127.0.0.1:{port}/mysql");
    let mut connection = rsql_driver_mysql::Driver
        .connect(database_url.as_str())
        .await?;
    assert_eq!(database_url, connection.url());

    test_connection_interface(&mut *connection).await?;
    assert!(connection.is_healthy().await);
    test_unsigned_and_set_columns(&mut *connection).await?;
    test_data_types(&mut *connection).await?;
    test_mysql_transactions(&database_url).await?;

    container.stop().await?;
    container.rm().await?;
    Ok(())
}

async fn test_mysql_transactions(database_url: &str) -> Result {
    use rsql_driver::{
        TransactionExt, TypedConnection, TypedConnectionExt, TypedDriver, TypedTransactionExt,
    };

    let mut conn = TypedDriver::connect(&rsql_driver_mysql::Driver, database_url).await?;
    let _ = conn
        .execute(
            "CREATE TABLE tx_items (id INT PRIMARY KEY, name VARCHAR(50)) ENGINE=InnoDB",
            (),
        )
        .await?;

    test_mysql_explain(&mut conn).await?;
    test_mysql_tx_commit_and_savepoint(&mut conn).await?;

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

    // Drop uncommitted transaction -> dirty -> reset recovers cleanly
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
    assert!(conn.begin_transaction().await.is_err());
    Ok(())
}

async fn test_mysql_explain(conn: &mut rsql_driver_mysql::Connection) -> Result {
    use rsql_driver::{TypedConnection, TypedTransaction, TypedTransactionExt};

    let explain = "EXPLAIN SELECT 1";
    let _ = conn
        .execute_refs("EXPLAIN SELECT ?", &[rsql_driver::ValueRef::I32(1)])
        .await?;
    let _ = conn.prepare(explain).await?;
    let mut tx = conn.begin_transaction().await?;
    let _ = tx.execute("EXPLAIN SELECT ?", (2i32,)).await?;
    let statement = tx.prepare(explain).await?;
    let mut rows = tx.query(explain, ()).await?;
    assert!(rows.next().await?.is_some());
    drop(rows);
    let mut rows = tx.query_prepared(&statement, ()).await?;
    assert!(rows.next().await?.is_some());
    drop(rows);
    tx.rollback().await?;
    Ok(())
}

async fn test_mysql_tx_commit_and_savepoint(conn: &mut rsql_driver_mysql::Connection) -> Result {
    use rsql_driver::{Row, TypedConnection, TypedTransaction, TypedTransactionExt};

    let mut tx = conn.begin_transaction().await?;
    let ins_stmt = tx
        .prepare("INSERT INTO tx_items (id, name) VALUES (?, ?)")
        .await?;
    let _ins_cached = tx
        .prepare("INSERT INTO tx_items (id, name) VALUES (?, ?)")
        .await?;
    assert_eq!(
        tx.execute_prepared(&ins_stmt, (1i32, "committed")).await?,
        1
    );

    let sel_stmt = tx.prepare("SELECT name FROM tx_items WHERE id = ?").await?;
    let mut pqr = tx.query_prepared(&sel_stmt, (1i32,)).await?;
    assert_eq!(
        pqr.next().await?.ok_or("row")?.get_str(0)?,
        Some("committed")
    );
    drop(pqr);
    let mut cqr = tx
        .query("SELECT name FROM tx_items WHERE id = ?", (1i32,))
        .await?;
    assert!(cqr.next().await?.is_some());
    drop(cqr);

    let _ = tx
        .execute("CREATE TEMPORARY TABLE mysql_tx_ddl (x INT)", ())
        .await?;
    let _ = tx.execute("DROP TEMPORARY TABLE mysql_tx_ddl", ()).await?;

    test_mysql_tx_external_statements(&mut tx).await?;

    tx.savepoint("sp1").await?;
    let _ = tx
        .execute(
            "INSERT INTO tx_items (id, name) VALUES (?, ?)",
            (2i32, "sp"),
        )
        .await?;
    tx.rollback_to_savepoint("sp1").await?;
    tx.release_savepoint("sp1").await?;
    let count: (i64,) = tx.query_one_as("SELECT COUNT(*) FROM tx_items", ()).await?;
    assert_eq!(count, (1,));
    tx.commit().await?;
    assert!(!conn.is_dirty());
    Ok(())
}

async fn test_mysql_tx_external_statements(
    tx: &mut rsql_driver_mysql::MySqlTransaction<'_>,
) -> Result {
    use rsql_driver::{ResultSchema, Row, Statement, TypedTransaction, TypedTransactionExt};

    assert!(
        tx.prepare("SELECT * FROM no_such_mysql_tx_tbl")
            .await
            .is_err()
    );
    assert!(tx.execute("INVALID SQL SYNTAX", ()).await.is_err());

    let ext_schema = Statement::new(
        "SELECT name FROM tx_items WHERE id = ?",
        ResultSchema::from_names(["name"]),
    );
    let mut ext_qr = tx.query_prepared(&ext_schema, (999i32,)).await?;
    assert!(ext_qr.next().await?.is_none());
    drop(ext_qr);

    let ext_empty = Statement::new(
        "SELECT id FROM tx_items WHERE id = ?",
        ResultSchema::empty(),
    );
    let mut ext_qr2 = tx.query_prepared(&ext_empty, (1i32,)).await?;
    assert_eq!(ext_qr2.next().await?.ok_or("row")?.get_i32(0)?, Some(1));
    drop(ext_qr2);
    Ok(())
}

async fn test_connection_interface(connection: &mut dyn Connection) -> Result {
    let _ = connection
        .execute("CREATE TABLE person (id INTEGER, name VARCHAR(20))", ())
        .await?;

    let rows = connection
        .execute("INSERT INTO person (id, name) VALUES (1, 'foo')", ())
        .await?;
    assert_eq!(rows, 1);

    let mut query_result = connection.query("SELECT id, name FROM person", ()).await?;
    assert_eq!(
        query_result.schema().column_names().collect::<Vec<_>>(),
        vec!["id", "name"]
    );
    let row = query_result.next().await?.ok_or("row")?;
    assert_eq!(
        row.to_owned_values()?,
        vec![Value::I32(1), Value::String("foo".to_string())]
    );
    assert!(query_result.next().await?.is_none());
    drop(query_result);

    let metadata = connection.metadata().await?;
    let catalog = metadata.current_catalog().ok_or("catalog")?;
    let schema = catalog.current_schema().ok_or("schema")?;
    assert!(schema.tables().any(|table| table.name() == "person"));

    Ok(())
}

async fn test_unsigned_and_set_columns(connection: &mut dyn Connection) -> Result {
    let _ = connection.execute(
        "CREATE TEMPORARY TABLE more_types (a TINYINT UNSIGNED, b SMALLINT UNSIGNED, c INT UNSIGNED, flags SET('a','b'))",
        (),
    ).await?;
    let _ = connection
        .execute(
            "INSERT INTO more_types VALUES (255, 65535, 4294967295, 'a,b')",
            (),
        )
        .await?;
    let mut query = connection.query("SELECT * FROM more_types", ()).await?;
    let row = query.next().await?.ok_or("unsigned values")?;
    assert_eq!(
        row.schema().column_names().collect::<Vec<_>>(),
        ["a", "b", "c", "flags"]
    );
    assert_eq!(
        row.to_owned_values()?,
        [
            Value::U8(u8::MAX),
            Value::U16(u16::MAX),
            Value::U32(u32::MAX),
            Value::String("a,b".to_string())
        ]
    );
    Ok(())
}

async fn test_data_types(connection: &mut dyn Connection) -> Result {
    let sql = indoc! {r"
            CREATE TABLE data_types (
                char_type CHAR,
                varchar_type VARCHAR(50),
                text_type TEXT,
                binary_type BINARY(3),
                varbinary_type VARBINARY(50),
                blob_type BLOB,
                tinyint_type TINYINT,
                smallint_type SMALLINT,
                mediumint_type MEDIUMINT,
                int_type INT,
                bigint_type BIGINT,
                bigint_unsigned_type BIGINT UNSIGNED,
                decimal_type DECIMAL(5,2),
                float_type FLOAT,
                double_type DOUBLE,
                date_type DATE,
                time_type TIME,
                datetime_type DATETIME,
                timestamp_type TIMESTAMP,
                json_type JSON
            )
        "};
    let _ = connection.execute(sql, ()).await?;

    let sql = indoc! {r#"
            INSERT INTO data_types (
                char_type, varchar_type, text_type, binary_type, varbinary_type, blob_type,
                tinyint_type, smallint_type, mediumint_type, int_type, bigint_type,
                bigint_unsigned_type, decimal_type, float_type, double_type, date_type, time_type,
                datetime_type, timestamp_type, json_type
            ) VALUES (
                 'a', 'foo', 'foo', 'foo', 'foo', 'foo',
                 127, 32767, 8388607, 2147483647, 9223372036854775807, 18446744073709551615,
                 123.45, 123.0, 123.0, '2022-01-01', '14:30:00', '2022-01-01 14:30:00',
                 '2022-01-01 14:30:00', '{"key": "value"}'
             )
        "#};
    let _ = connection.execute(sql, ()).await?;

    let sql = indoc! {r"
            SELECT char_type, varchar_type, text_type, binary_type, varbinary_type, blob_type,
                   tinyint_type, smallint_type, mediumint_type, int_type, bigint_type,
                   bigint_unsigned_type, decimal_type, float_type, double_type, date_type,
                   time_type, datetime_type, timestamp_type, json_type
              FROM data_types
        "};
    let mut query_result = connection.query(sql, ()).await?;
    let row = query_result.next().await?.ok_or("row")?;
    assert_eq!(
        row.to_owned_values()?,
        vec![
            Value::String("a".to_string()),
            Value::String("foo".to_string()),
            Value::String("foo".to_string()),
            Value::Bytes(b"foo".to_vec()),
            Value::Bytes(b"foo".to_vec()),
            Value::Bytes(b"foo".to_vec()),
            Value::I8(127),
            Value::I16(32_767),
            Value::I32(8_388_607),
            Value::I32(2_147_483_647),
            Value::I64(9_223_372_036_854_775_807),
            Value::U64(18_446_744_073_709_551_615),
            Value::Decimal(rust_decimal::Decimal::from_str("123.45")?),
            Value::F32(123.0),
            Value::F64(123.0),
            Value::Date(civil::date(2022, 1, 1)),
            Value::Time(civil::time(14, 30, 0, 0)),
            Value::DateTime(civil::datetime(2022, 1, 1, 14, 30, 0, 0)),
            Value::DateTime(civil::datetime(2022, 1, 1, 14, 30, 0, 0)),
            Value::from(json!({"key": "value"}))
        ]
    );
    assert!(query_result.next().await?.is_none());
    drop(query_result);

    test_typed_getters_and_nulls(connection).await?;
    Ok(())
}

async fn test_typed_getters_and_nulls(connection: &mut dyn Connection) -> Result {
    let _ = connection
        .execute(
            "CREATE TABLE typed_vals (
                b BOOLEAN,
                i8_col TINYINT,
                i16_col SMALLINT,
                i32_col INT,
                i64_col BIGINT,
                u8_col TINYINT UNSIGNED,
                u16_col SMALLINT UNSIGNED,
                u32_col INT UNSIGNED,
                f32_col FLOAT,
                f64_col DOUBLE,
                txt_col VARCHAR(20),
                js_col JSON,
                bin_col VARBINARY(20),
                d_col DATE,
                t_col TIME,
                dt_col DATETIME,
                ts_col TIMESTAMP
            )",
            (),
        )
        .await?;
    let _ = connection
        .execute(
            "INSERT INTO typed_vals VALUES
                (TRUE, 1, 2, 3, 4, 5, 6, 7, 1.5, 2.5, 'hi', '{\"a\":1}', X'6162', '2024-01-01', '01:02:03', '2024-01-01 01:02:03', '2024-01-01 01:02:03'),
                (NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
            (),
        )
        .await?;

    let mut qr = connection
        .query(
            "SELECT b, i8_col, i16_col, i32_col, i64_col, u8_col, u16_col, u32_col, \
                    f32_col, f64_col, txt_col, js_col, bin_col, d_col, t_col, dt_col, ts_col, NULL AS n_col \
             FROM typed_vals",
            (),
        )
        .await?;
    let r0 = qr.next().await?.ok_or("r0")?;
    verify_mysql_typed_row_values(r0)?;

    let r1 = qr.next().await?.ok_or("r1")?;
    verify_mysql_typed_row_nulls(r1)?;
    drop(qr);

    let stmt = connection
        .prepare("SELECT i32_col, txt_col FROM typed_vals WHERE i32_col = ?")
        .await?;
    let mut pqr = connection.query_prepared(&stmt, (3i32,)).await?;
    let prow = pqr.next().await?.ok_or("prow")?;
    assert_eq!(prow.get_i32(0)?, Some(3));
    drop(pqr);
    let _ = connection
        .execute("ALTER TABLE typed_vals ADD COLUMN extra INT DEFAULT 0", ())
        .await?;
    exercise_mysql_cache_and_ddl(connection).await?;
    let _ = connection.execute_batch("SELECT 1;").await?;
    assert!(connection.execute("INVALID SQL SYNTAX", ()).await.is_err());
    assert!(connection.execute_batch("INVALID BATCH SQL").await.is_err());
    Ok(())
}

async fn exercise_mysql_cache_and_ddl(connection: &mut dyn Connection) -> Result {
    // First non-prepared query populates the decoder cache; second hits it.
    let mut cached1 = connection
        .query(
            "SELECT i32_col, txt_col FROM typed_vals WHERE i32_col = ?",
            (3i32,),
        )
        .await?;
    assert!(cached1.next().await?.is_some());
    drop(cached1);
    let mut cached2 = connection
        .query(
            "SELECT i32_col, txt_col FROM typed_vals WHERE i32_col = ?",
            (3i32,),
        )
        .await?;
    assert!(cached2.next().await?.is_some());
    drop(cached2);
    // Zero-row query and DDL via query_refs exercise empty-result and invalidation paths.
    let mut empty_qr = connection
        .query("SELECT i32_col FROM typed_vals WHERE i32_col = 999", ())
        .await?;
    assert!(empty_qr.next().await?.is_none());
    drop(empty_qr);
    let mut ddl_qr = connection
        .query("CREATE TABLE mysql_qddl (id INT)", ())
        .await?;
    assert!(ddl_qr.next().await?.is_none());
    drop(ddl_qr);
    Ok(())
}

fn verify_mysql_typed_row_values(r0: &dyn rsql_driver::Row) -> Result {
    assert!(!r0.is_null(0)?);
    assert!(r0.is_null(17)?);
    assert!(r0.is_null(99).is_err());
    assert_eq!(r0.get_bool(0)?, Some(true));
    assert!(r0.get_bool(10).is_err());
    for idx in [1, 2, 3, 5, 6] {
        assert!(r0.get_i32(idx)?.is_some());
    }
    assert_eq!(r0.get_i32(4)?, Some(4));
    for idx in [1, 2, 3, 4, 5, 6, 7] {
        assert!(r0.get_i64(idx)?.is_some());
    }
    assert!(r0.get_i64(10).is_err());
    assert_eq!(r0.get_f32(8)?.map(f32::to_bits), Some(1.5f32.to_bits()));
    assert_eq!(r0.get_f32(1)?.map(f32::to_bits), Some(1.0f32.to_bits()));
    assert_eq!(r0.get_f64(8)?.map(f64::to_bits), Some(1.5f64.to_bits()));
    assert_eq!(r0.get_f64(9)?.map(f64::to_bits), Some(2.5f64.to_bits()));
    assert_eq!(r0.get_f64(1)?.map(f64::to_bits), Some(1.0f64.to_bits()));
    assert_eq!(r0.get_str(10)?, Some("hi"));
    assert_eq!(r0.get_str(11)?, Some(r#"{"a": 1}"#));
    assert!(r0.get_str(1).is_err());
    assert_eq!(r0.get_bytes(12)?, Some(b"ab".as_slice()));
    assert!(r0.get_bytes(1).is_err());
    Ok(())
}

fn verify_mysql_typed_row_nulls(r1: &dyn rsql_driver::Row) -> Result {
    assert!(r1.is_null(0)?);
    assert_eq!(r1.get_bool(17)?, None);
    assert_eq!(r1.get_i32(17)?, None);
    assert_eq!(r1.get_i64(17)?, None);
    assert_eq!(r1.get_f32(17)?, None);
    assert_eq!(r1.get_f64(17)?, None);
    assert_eq!(r1.get_str(17)?, None);
    assert_eq!(r1.get_bytes(17)?, None);
    // Fallback NULL arms on non-matching column kinds
    assert_eq!(r1.get_bool(1)?, None);
    assert_eq!(r1.get_i32(0)?, None);
    assert_eq!(r1.get_i64(0)?, None);
    assert_eq!(r1.get_f32(0)?, None);
    assert_eq!(r1.get_f64(0)?, None);
    assert_eq!(r1.get_str(0)?, None);
    assert_eq!(r1.get_bytes(0)?, None);
    for idx in 13..=16 {
        assert_eq!(r1.get_ref(idx)?, rsql_driver::ValueRef::Null);
    }
    Ok(())
}

#[tokio::test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "requires Docker with Linux containers"
)]
async fn test_mysql_metadata() -> Result {
    let image =
        testcontainers::ContainerRequest::from(testcontainers_modules::mysql::Mysql::default());
    let container = image.start().await?;
    let port = container.get_host_port_ipv4(3306).await?;

    let database_url = &format!("mysql://root@127.0.0.1:{port}/mysql");
    let mut connection = rsql_driver_mysql::Driver
        .connect(database_url.as_str())
        .await?;

    test_schema(&mut *connection).await?;

    container.stop().await?;
    container.rm().await?;
    Ok(())
}

#[expect(
    clippy::cognitive_complexity,
    reason = "integration test asserts tables, columns, primary keys, indexes, and foreign keys"
)]
async fn test_schema(connection: &mut dyn Connection) -> Result {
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
    let catalog = metadata.current_catalog().ok_or("catalog")?;
    let schema = catalog.current_schema().ok_or("schema")?;

    let contacts_table = schema.get("contacts").ok_or("contacts table")?;
    assert_eq!(contacts_table.name(), "contacts");
    assert_eq!(contacts_table.columns().len(), 2);
    let id_column = contacts_table.get_column("id").ok_or("id column")?;
    assert_eq!(id_column.name(), "id");
    assert_eq!(id_column.data_type(), "int");
    assert!(id_column.not_null());
    assert_eq!(id_column.default(), None);
    let email_column = contacts_table.get_column("email").ok_or("email column")?;
    assert_eq!(email_column.name(), "email");
    assert_eq!(email_column.data_type(), "varchar(20)");
    assert!(!email_column.not_null());
    assert_eq!(email_column.default(), None);

    assert_eq!(contacts_table.indexes().len(), 1);
    let primary_key_index = contacts_table.get_index("PRIMARY").ok_or("index")?;
    assert_eq!(primary_key_index.name(), "PRIMARY");
    assert_eq!(primary_key_index.columns(), ["id"]);
    assert!(primary_key_index.unique());

    let users_table = schema.get("users").ok_or("users table")?;
    assert_eq!(users_table.name(), "users");
    assert_eq!(users_table.columns().len(), 2);
    let id_column = users_table.get_column("id").ok_or("id column")?;
    assert_eq!(id_column.name(), "id");
    assert_eq!(id_column.data_type(), "int");
    assert!(id_column.not_null());
    assert_eq!(id_column.default(), None);
    let email_column = users_table.get_column("email").ok_or("email column")?;
    assert_eq!(email_column.name(), "email");
    assert_eq!(email_column.data_type(), "varchar(20)");
    assert!(!email_column.not_null());
    assert_eq!(email_column.default(), None);

    assert_eq!(users_table.indexes().len(), 1);
    let primary_key_index = users_table.get_index("PRIMARY").ok_or("index")?;
    assert_eq!(primary_key_index.name(), "PRIMARY");
    assert_eq!(primary_key_index.columns(), ["id"]);
    assert!(primary_key_index.unique());

    Ok(())
}
