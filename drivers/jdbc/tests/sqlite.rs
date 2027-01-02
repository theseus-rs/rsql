#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use rsql_driver::{
    BoxQueryResult, Connection, ConnectionExt, Driver, QueryResult, QueryResultExt,
    StatementMetadata, Value,
};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const SQLITE_JDBC_VERSION: &str = "3.55.0.0";

async fn next_values(result: &mut BoxQueryResult<'_>) -> Result<Option<Vec<Value>>> {
    match result.next().await? {
        Some(row) => Ok(Some(row.to_owned_values()?)),
        None => Ok(None),
    }
}

fn sqlite_url(database: &str, include_driver: bool) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    serializer.append_pair(
        "dependency",
        &format!("org.xerial:sqlite-jdbc:{SQLITE_JDBC_VERSION}"),
    );
    if include_driver {
        serializer.append_pair("driver", "org.sqlite.JDBC");
    }
    let parameters = serializer.finish();
    format!("jdbc:sqlite:{database}?{parameters}")
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn sqlite_jdbc() -> Result<()> {
    let url = sqlite_url(":memory:", true);
    let driver = rsql_driver_jdbc::Driver;
    assert!(
        driver.identifier() == "jdbc",
        "unexpected driver identifier"
    );
    let mut connection = driver.connect(&url).await?;
    assert!(connection.url() == url, "connection URL changed");
    assert!(connection.is_healthy().await);
    let outcome = async {
        let version = scalar(connection.as_mut(), "SELECT sqlite_version()", None).await?;
        assert!(
            matches!(&version, Value::String(text) if !text.is_empty()),
            "expected non-empty SQLite version, got {version:?}"
        );
        query_and_execute(connection.as_mut())
            .await
            .map_err(|error| format!("query/execute: {error}"))?;
        batch_reads_and_early_drop(connection.as_mut()).await?;
        scalar_types(connection.as_mut())
            .await
            .map_err(|error| format!("scalar results: {error}"))?;
        parameter_types(connection.as_mut())
            .await
            .map_err(|error| format!("parameters: {error}"))?;
        transactions(connection.as_mut())
            .await
            .map_err(|error| format!("transactions: {error}"))?;
        metadata(connection.as_mut())
            .await
            .map_err(|error| format!("metadata: {error}"))?;
        errors(connection.as_mut())
            .await
            .map_err(|error| format!("errors: {error}"))?;
        Result::<()>::Ok(())
    }
    .await;
    connection.close().await?;
    outcome?;
    assert!(!connection.is_healthy().await);
    connection.close().await?;
    assert!(
        connection.query("SELECT 1", ()).await.is_err(),
        "querying a closed connection should fail"
    );
    assert!(
        connection.execute("SELECT 1", ()).await.is_err(),
        "executing on a closed connection should fail"
    );
    assert!(
        connection.metadata().await.is_err(),
        "metadata on a closed connection should fail"
    );
    assert!(
        driver
            .connect(&url.replace("org.sqlite.JDBC", "missing.Driver"))
            .await
            .is_err(),
        "connecting with a missing driver class should fail"
    );
    Ok(())
}

#[test_log::test(tokio::test(flavor = "multi_thread"))]
async fn sqlite_jdbc_persistent_database() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("test.sqlite");
    let explicit_url = sqlite_url(&database.to_string_lossy(), true);
    let driver = rsql_driver_jdbc::Driver;
    let mut connection = driver.connect(&explicit_url).await?;
    connection
        .execute(
            "CREATE TABLE persisted (id INTEGER PRIMARY KEY, name TEXT, payload BLOB)",
            (),
        )
        .await?;
    let payload = vec![0u8, 127, 128, 255];
    connection
        .execute(
            "INSERT INTO persisted VALUES (?, ?, ?)",
            (42i32, "O'Reilly 🦀", &payload),
        )
        .await?;
    connection.close().await?;

    // Reopen using DriverManager service discovery (without specifying driver=).
    let discovered_url = sqlite_url(&database.to_string_lossy(), false);
    let mut reopened = driver
        .connect(&discovered_url)
        .await
        .map_err(|error| format!("DriverManager discovery: {error}"))?;
    let mut result = reopened
        .query(
            "SELECT id, name, payload FROM persisted WHERE id = ?",
            (42i32,),
        )
        .await?;
    assert!(
        result.schema().column_names().eq(["id", "name", "payload"]),
        "unexpected persisted columns"
    );
    assert!(
        next_values(&mut result).await?
            == Some(vec![
                Value::I32(42),
                Value::String("O'Reilly 🦀".into()),
                Value::Bytes(payload),
            ]),
        "the row should persist after reconnecting"
    );
    assert!(result.next().await?.is_none(), "unexpected extra row");
    drop(result);
    reopened.close().await?;
    Ok(())
}

async fn scalar(
    connection: &mut dyn Connection,
    sql: &str,
    parameter: Option<&Value>,
) -> Result<Value> {
    let parameters: Vec<&dyn rsql_driver::ToSql> = parameter
        .into_iter()
        .map(|value| value as &dyn rsql_driver::ToSql)
        .collect();
    let mut result = connection
        .query(sql, &parameters)
        .await
        .map_err(|error| format!("{sql}: {error}"))?;
    assert_eq!(result.columns().len(), 1, "{sql}");
    let row = next_values(&mut result).await?.ok_or("Missing row")?;
    assert_eq!(row.len(), 1, "{sql}");
    let value = row.into_iter().next().ok_or("Missing value")?;
    assert!(result.next().await?.is_none(), "{sql}");
    Ok(value)
}

#[expect(
    clippy::cognitive_complexity,
    reason = "integration test verifies multiple SQL queries and value types sequentially"
)]
async fn query_and_execute(connection: &mut dyn Connection) -> Result<()> {
    assert!(matches!(
        connection.parse_sql("CREATE TABLE sample(id INT)"),
        StatementMetadata::DDL
    ));
    assert!(matches!(
        connection.parse_sql("SELECT 1"),
        StatementMetadata::Query
    ));
    assert!(matches!(
        connection.parse_sql("INSERT INTO sample VALUES (1)"),
        StatementMetadata::DML
    ));
    assert_eq!(
        connection
            .execute("CREATE TABLE sample(id INTEGER PRIMARY KEY, name TEXT)", ())
            .await?,
        0
    );
    assert_eq!(
        connection
            .execute("INSERT INTO sample VALUES (?, ?)", (1i32, "O'Reilly 🦀 ?"))
            .await?,
        1
    );
    assert_eq!(
        connection
            .execute("INSERT INTO sample VALUES (2, 'two'), (3, 'three')", ())
            .await?,
        2
    );
    let mut rows = connection
        .query(
            "SELECT id AS \"Identifier\", name FROM sample ORDER BY id",
            (),
        )
        .await?;
    assert!(rows.schema().column_names().eq(["Identifier", "name"]));
    assert_eq!(
        next_values(&mut rows).await?,
        Some(vec![Value::I32(1), Value::String("O'Reilly 🦀 ?".into())])
    );
    assert_eq!(
        next_values(&mut rows).await?,
        Some(vec![Value::I32(2), Value::String("two".into())])
    );
    assert_eq!(
        next_values(&mut rows).await?,
        Some(vec![Value::I32(3), Value::String("three".into())])
    );
    assert!(rows.next().await?.is_none());
    assert!(rows.next().await?.is_none());
    drop(rows);
    let mut empty = connection
        .query("SELECT id, name FROM sample WHERE 1 = 0", ())
        .await?;
    assert!(empty.schema().column_names().eq(["id", "name"]));
    assert!(empty.next().await?.is_none());
    drop(empty);
    assert_eq!(
        connection
            .execute("UPDATE sample SET name = ? WHERE id = ?", ("updated", 2i32))
            .await?,
        1
    );
    assert_eq!(
        connection
            .execute("DELETE FROM sample WHERE id > ?", (1i32,))
            .await?,
        2
    );
    assert_eq!(
        connection
            .execute("DELETE FROM sample WHERE id = 999", ())
            .await?,
        0
    );
    let mut returning = connection
        .query("INSERT INTO sample VALUES (4, 'four') RETURNING id", ())
        .await?;
    assert_eq!(
        next_values(&mut returning).await?,
        Some(vec![Value::I32(4)])
    );
    assert!(returning.next().await?.is_none());
    drop(returning);

    // Exercise ValueRef::Json parameter binding through JDBC setBytes
    let mut json_res = connection
        .query_refs("SELECT ?", &[rsql_driver::ValueRef::Json(r#"{"a":1}"#)])
        .await?;
    assert!(json_res.next().await?.is_some());
    drop(json_res);
    result_shapes(connection).await
}

async fn result_shapes(connection: &mut dyn Connection) -> Result<()> {
    let mut duplicate_labels = connection
        .query("SELECT 1 AS same, 2 AS same, NULL AS empty", ())
        .await?;
    assert!(
        duplicate_labels
            .schema()
            .column_names()
            .eq(["same", "same", "empty"])
    );
    assert_eq!(
        next_values(&mut duplicate_labels).await?,
        Some(vec![Value::I32(1), Value::I32(2), Value::Null])
    );
    drop(duplicate_labels);
    let mut mixed_nulls = connection
        .query(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 3) \
             SELECT n, CASE WHEN n = 2 THEN NULL ELSE n END AS nullable FROM seq",
            (),
        )
        .await?;
    for (n, value) in [(1, Value::I32(1)), (2, Value::Null), (3, Value::I32(3))] {
        assert_eq!(
            next_values(&mut mixed_nulls).await?,
            Some(vec![Value::I32(n), value])
        );
    }
    assert!(mixed_nulls.next().await?.is_none());
    Ok(())
}

async fn batch_reads_and_early_drop(connection: &mut dyn Connection) -> Result<()> {
    // A dropped cursor must release its statement on the next operation.
    let unconsumed = connection.query("SELECT 1", ()).await?;
    assert!(format!("{unconsumed:?}").contains("Idle"));
    drop(unconsumed);

    let mut rows = connection.query(
        "WITH RECURSIVE numbers(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM numbers WHERE n < 257) SELECT n FROM numbers",
        (),
    ).await?;
    let mut count = 0;
    while let Some(batch) = rows.next_batch().await? {
        let column = batch.column(0)?;
        for index in 0..batch.num_rows() {
            count += 1;
            assert_eq!(
                column.get_value_ref(index)?,
                rsql_driver::ValueRef::I32(count)
            );
        }
    }
    assert_eq!(count, 257);
    assert!(rows.current_batch().is_none());
    Ok(())
}

async fn scalar_types(connection: &mut dyn Connection) -> Result<()> {
    connection
        .execute(
            "CREATE TABLE types_table (
                id INTEGER PRIMARY KEY,
                tiny TINYINT,
                small SMALLINT,
                int_col INTEGER,
                big BIGINT,
                real_col REAL,
                double_col DOUBLE,
                char_col CHAR(5),
                varchar_col VARCHAR(32),
                text_col TEXT,
                blob_col BLOB,
                bool_col BOOLEAN
            )",
            (),
        )
        .await?;
    connection
        .execute(
            "INSERT INTO types_table VALUES \
             (1, -128, -32768, -2147483648, -9223372036854775808, 1.25, -1.25, 'hello', 'héllo 🦀', '', X'00017F80FF', 1), \
             (2, 127, 32767, 2147483647, 9223372036854775807, -0.5, 2.5, 'world', 'text', 'abc', X'', 0), \
             (3, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
            (),
        )
        .await?;
    let mut rows = connection
        .query(
            "SELECT tiny, small, int_col, big, real_col, double_col, char_col, varchar_col, text_col, blob_col, bool_col \
             FROM types_table ORDER BY id",
            (),
        )
        .await?;
    assert_eq!(
        next_values(&mut rows).await?,
        Some(vec![
            Value::I8(i8::MIN),
            Value::I16(i16::MIN),
            Value::I32(i32::MIN),
            Value::I64(i64::MIN),
            Value::F32(1.25),
            Value::F64(-1.25),
            Value::String("hello".into()),
            Value::String("héllo 🦀".into()),
            Value::String(String::new()),
            Value::Bytes(vec![0, 1, 127, 128, 255]),
            Value::Bool(true),
        ])
    );
    assert_eq!(
        next_values(&mut rows).await?,
        Some(vec![
            Value::I8(i8::MAX),
            Value::I16(i16::MAX),
            Value::I32(i32::MAX),
            Value::I64(i64::MAX),
            Value::F32(-0.5),
            Value::F64(2.5),
            Value::String("world".into()),
            Value::String("text".into()),
            Value::String("abc".into()),
            Value::Bytes(vec![]),
            Value::Bool(false),
        ])
    );
    assert_eq!(next_values(&mut rows).await?, Some(vec![Value::Null; 11]));
    assert!(rows.next().await?.is_none());
    Ok(())
}

async fn parameter_types(connection: &mut dyn Connection) -> Result<()> {
    let uuid = "123e4567-e89b-12d3-a456-426614174000";
    let value = Value::Uuid(uuid.parse()?);
    assert_eq!(
        scalar(connection, "SELECT ?", Some(&value)).await?,
        Value::String(uuid.to_string())
    );
    connection
        .execute(
            "CREATE TABLE param_table (
                b BOOLEAN,
                i8_col TINYINT,
                i16_col SMALLINT,
                i32_col INTEGER,
                i64_col BIGINT,
                i128_col TEXT,
                u8_col SMALLINT,
                u16_col INTEGER,
                u32_col BIGINT,
                u64_col TEXT,
                u128_col TEXT,
                f32_col REAL,
                f64_col DOUBLE,
                dec_col TEXT,
                s_col TEXT,
                blob_col BLOB,
                null_col TEXT
            )",
            (),
        )
        .await?;
    let bytes = vec![0u8, 127, 128, 255];
    let decimal: rust_decimal::Decimal = "123456.789012".parse()?;
    connection
        .execute(
            "INSERT INTO param_table VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            [
                &true as &dyn rsql_driver::ToSql,
                &i8::MIN,
                &i16::MIN,
                &i32::MIN,
                &i64::MIN,
                &Value::I128(i128::MAX),
                &u8::MAX,
                &u16::MAX,
                &u32::MAX,
                &Value::U64(u64::MAX),
                &Value::U128(u128::MAX),
                &1.25f32,
                &-1.25f64,
                &Value::Decimal(decimal),
                &"'); DROP TABLE sample; -- 🦀 ?",
                &bytes,
                &Value::Null,
            ]
            .as_slice(),
        )
        .await?;
    let mut rows = connection.query("SELECT * FROM param_table", ()).await?;
    assert_eq!(
        next_values(&mut rows).await?,
        Some(vec![
            Value::Bool(true),
            Value::I8(i8::MIN),
            Value::I16(i16::MIN),
            Value::I32(i32::MIN),
            Value::I64(i64::MIN),
            Value::String(i128::MAX.to_string()),
            Value::I16(i16::from(u8::MAX)),
            Value::I32(i32::from(u16::MAX)),
            Value::I64(i64::from(u32::MAX)),
            Value::String(u64::MAX.to_string()),
            Value::String(u128::MAX.to_string()),
            Value::F32(1.25),
            Value::F64(-1.25),
            Value::String("123456.789012".into()),
            Value::String("'); DROP TABLE sample; -- 🦀 ?".into()),
            Value::Bytes(bytes),
            Value::Null,
        ])
    );
    assert!(rows.next().await?.is_none());
    drop(rows);

    // Verify binding NULL as a query parameter.
    assert_eq!(
        scalar(connection, "SELECT ?", Some(&Value::Null)).await?,
        Value::Null
    );
    Ok(())
}

async fn transactions(connection: &mut dyn Connection) -> Result<()> {
    connection.execute("BEGIN", ()).await?;
    connection
        .execute("INSERT INTO sample VALUES (10, 'rollback')", ())
        .await?;
    connection.execute("ROLLBACK", ()).await?;
    assert_eq!(
        scalar(
            connection,
            "SELECT count(*) FROM sample WHERE id = 10",
            None
        )
        .await?,
        Value::I32(0)
    );
    connection.execute("BEGIN", ()).await?;
    connection
        .execute("INSERT INTO sample VALUES (11, 'commit')", ())
        .await?;
    connection.execute("SAVEPOINT point", ()).await?;
    connection
        .execute("DELETE FROM sample WHERE id = 11", ())
        .await?;
    connection
        .execute("ROLLBACK TO SAVEPOINT point", ())
        .await?;
    connection.execute("COMMIT", ()).await?;
    assert_eq!(
        scalar(
            connection,
            "SELECT count(*) FROM sample WHERE id = 11",
            None
        )
        .await?,
        Value::I32(1)
    );
    Ok(())
}

async fn metadata(connection: &mut dyn Connection) -> Result<()> {
    connection.execute("PRAGMA foreign_keys = ON", ()).await?;
    connection.execute("CREATE TABLE parent (b INTEGER NOT NULL, a INTEGER NOT NULL, label TEXT DEFAULT 'default', PRIMARY KEY (b, a))", ()).await?;
    connection.execute("CREATE TABLE child (id INTEGER PRIMARY KEY, b INTEGER, a INTEGER, CONSTRAINT child_parent FOREIGN KEY (b, a) REFERENCES parent(b, a))", ()).await?;
    connection
        .execute("CREATE UNIQUE INDEX parent_label ON parent(label)", ())
        .await?;
    connection
        .execute("CREATE INDEX parent_reverse ON parent(a, b)", ())
        .await?;
    connection
        .execute(
            "CREATE VIEW parent_view AS SELECT b, a, label FROM parent",
            (),
        )
        .await?;
    connection
        .execute("CREATE TABLE pattern_1 (one INTEGER)", ())
        .await?;
    connection
        .execute("CREATE TABLE patternA1 (two INTEGER)", ())
        .await?;
    let metadata = connection.metadata().await?;
    let catalog = metadata.current_catalog().ok_or("current catalog")?;
    assert!(catalog.current());
    let schema = catalog.current_schema().ok_or("current schema")?;
    assert!(schema.current());
    assert!(
        schema.get("sqlite_schema").is_none(),
        "system table sqlite_schema should not be exposed as a user table"
    );
    assert!(
        schema.get("sqlite_autoindex_parent_1").is_none(),
        "autoindex should not be exposed as a user table"
    );
    parent_metadata(schema)?;
    child_and_view_metadata(schema)?;
    Ok(())
}

fn parent_metadata(schema: &rsql_driver::Schema) -> Result<()> {
    let parent = schema.get("parent").ok_or("parent table")?;
    assert!(
        parent
            .columns()
            .map(rsql_driver::Column::name)
            .collect::<Vec<_>>()
            == ["b", "a", "label"],
        "unexpected parent columns or column order"
    );
    let b = parent.get_column("b").ok_or("b column")?;
    assert!(b.data_type() == "INTEGER", "b should have type INTEGER");
    assert!(b.not_null(), "b should be NOT NULL");
    assert!(b.default().is_none(), "b should have no default");
    let label = parent.get_column("label").ok_or("label column")?;
    assert!(label.data_type() == "TEXT", "label should have type TEXT");
    assert!(!label.not_null(), "label should be nullable");
    assert!(
        label.default() == Some("'default'"),
        "unexpected label default: {:?}",
        label.default()
    );
    let primary = parent.primary_key().ok_or("primary key")?;
    assert!(
        !primary.inferred(),
        "the primary key should not be inferred"
    );
    assert!(
        primary.columns() == ["b", "a"],
        "unexpected primary key columns or column order"
    );
    let unique_index = parent.get_index("parent_label").ok_or("unique index")?;
    assert!(
        unique_index.columns() == ["label"],
        "unexpected unique index columns"
    );
    assert!(unique_index.unique(), "parent_label should be unique");
    let composite_index = parent
        .get_index("parent_reverse")
        .ok_or("composite index")?;
    assert!(
        composite_index.columns() == ["a", "b"],
        "unexpected composite index columns or column order"
    );
    assert!(
        !composite_index.unique(),
        "parent_reverse should not be unique"
    );
    Ok(())
}

fn child_and_view_metadata(schema: &rsql_driver::Schema) -> Result<()> {
    let child = schema.get("child").ok_or("child table")?;
    let foreign = child
        .foreign_keys()
        .find(|key| key.name() == "child_parent")
        .ok_or("foreign key")?;
    assert!(
        foreign.columns() == ["b", "a"],
        "unexpected foreign key columns or column order"
    );
    assert!(
        foreign.referenced_table() == "parent",
        "the foreign key should reference parent"
    );
    assert!(
        foreign.referenced_columns() == ["b", "a"],
        "unexpected referenced columns or column order"
    );
    assert!(
        !foreign.inferred(),
        "the foreign key should not be inferred"
    );
    let view = schema.get_view("parent_view").ok_or("view")?;
    assert!(view.name() == "parent_view", "unexpected view name");
    assert!(
        view.columns()
            .map(|column| (
                column.name(),
                column.data_type(),
                column.not_null(),
                column.default()
            ))
            .collect::<Vec<_>>()
            == [
                ("b", "INTEGER", false, None),
                ("a", "INTEGER", false, None),
                ("label", "TEXT", false, None),
            ],
        "unexpected view column metadata"
    );
    assert!(schema.get("parent_view").is_none(), "a view is not a table");
    assert!(schema.get_view("parent").is_none(), "a table is not a view");
    let pattern = schema.get("pattern_1").ok_or("literal underscore table")?;
    assert!(
        pattern.columns().len() == 1,
        "pattern_1 should have one column"
    );
    assert!(
        pattern.primary_key().is_none(),
        "pattern_1 should have no primary key"
    );
    assert!(
        pattern.indexes().len() == 0,
        "pattern_1 should have no indexes"
    );
    assert!(
        pattern.foreign_keys().len() == 0,
        "pattern_1 should have no foreign keys"
    );
    assert!(
        pattern.columns().next().ok_or("pattern column")?.name() == "one",
        "the underscore in pattern_1 should match literally"
    );
    Ok(())
}

async fn errors(connection: &mut dyn Connection) -> Result<()> {
    assert!(
        connection
            .query("SELECT missing FROM sample", ())
            .await
            .is_err()
    );
    assert!(
        connection
            .execute("INSERT INTO sample VALUES (1, 'duplicate')", ())
            .await
            .is_err()
    );
    assert!(connection.query("INVALID SQL SYNTAX", ()).await.is_err());
    assert!(connection.query("SELECT 1", (1i32,)).await.is_err());
    assert_eq!(scalar(connection, "SELECT 42", None).await?, Value::I32(42));
    Ok(())
}
