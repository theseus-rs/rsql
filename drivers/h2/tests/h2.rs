#![expect(
    clippy::panic_in_result_fn,
    reason = "test assertions intentionally panic when verification fails"
)]

use rsql_driver::{ConnectionExt, Driver, QueryResult, QueryResultExt, StatementMetadata, Value};

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn next_values(result: &mut rsql_driver::BoxQueryResult<'_>) -> Result<Option<Vec<Value>>> {
    match result.next().await? {
        Some(row) => Ok(Some(row.to_owned_values()?)),
        None => Ok(None),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn in_memory_database() -> Result<()> {
    let mut connection = rsql_driver_h2::Driver.connect("h2://").await?;
    assert!(connection.url() == "h2://", "connection URL changed");
    assert!(
        connection
            .execute(
                "CREATE TABLE person (id INTEGER PRIMARY KEY, name VARCHAR(100))",
                ()
            )
            .await?
            == 0,
        "creating a table should affect no rows"
    );
    assert!(
        connection
            .execute("INSERT INTO person VALUES (?, ?)", (1i32, "O'Reilly 🦀"))
            .await?
            == 1,
        "inserting a person should affect one row"
    );
    let mut result = connection
        .query("SELECT id, name FROM person WHERE id = ?", (1i32,))
        .await?;
    assert!(
        result.schema().column_names().eq(["ID", "NAME"]),
        "unexpected person columns"
    );
    assert!(
        next_values(&mut result).await?
            == Some(vec![Value::I32(1), Value::String("O'Reilly 🦀".into())]),
        "unexpected person row"
    );
    assert!(
        result.next().await?.is_none(),
        "unexpected extra person row"
    );
    drop(result);
    // H2 allows an empty projection. JDBC should still advance the cursor.
    let mut empty = connection.query("SELECT FROM person", ()).await?;
    assert!(empty.schema().is_empty());
    assert_eq!(next_values(&mut empty).await?, Some(Vec::new()));
    assert!(empty.next().await?.is_none());
    drop(empty);
    let mut version = connection.query("SELECT H2VERSION()", ()).await?;
    assert!(
        next_values(&mut version).await?
            == Some(vec![Value::String(rsql_driver_h2::H2_VERSION.into())]),
        "unexpected H2 version"
    );
    drop(version);
    let metadata = connection.metadata().await?;
    let schema = metadata
        .current_catalog_schema()
        .ok_or("Missing current schema")?;
    assert!(
        schema.get("PERSON").is_some(),
        "missing PERSON table metadata"
    );
    assert!(
        connection
            .query("SELECT missing FROM person", ())
            .await
            .is_err(),
        "querying a missing column should fail"
    );
    // Reuse this database for tests that do not need a fresh JVM or a reconnect.
    show_and_call_queries(connection.as_mut()).await?;
    json_documents(connection.as_mut()).await?;
    let id = "123e4567-e89b-12d3-a456-426614174000";
    let mut rows = connection
        .query("SELECT CAST(? AS VARCHAR)", (Value::Uuid(id.parse()?),))
        .await?;
    assert_eq!(
        next_values(&mut rows).await?,
        Some(vec![Value::String(id.into())])
    );
    drop(rows);
    connection.close().await?;
    connection.close().await?;
    assert!(
        connection.query("SELECT 1", ()).await.is_err(),
        "querying a closed connection should fail"
    );
    let mut fresh = rsql_driver_h2::Driver.connect("h2://").await?;
    assert!(
        fresh.query("SELECT * FROM person", ()).await.is_err(),
        "a fresh in-memory database should not contain the person table"
    );
    fresh.close().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn persistent_database() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let database = directory.path().join("database");
    let url = format!("h2:{};MODE=PostgreSQL", database.to_string_lossy());
    let mut connection = rsql_driver_h2::Driver.connect(&url).await?;
    connection
        .execute("CREATE TABLE persisted(id INTEGER)", ())
        .await?;
    connection
        .execute("INSERT INTO persisted VALUES (?)", (42i32,))
        .await?;
    connection.close().await?;
    let mut connection = rsql_driver_h2::Driver.connect(&url).await?;
    let mut result = connection.query("SELECT id FROM persisted", ()).await?;
    assert!(
        next_values(&mut result).await? == Some(vec![Value::I32(42)]),
        "the row should persist after reconnecting"
    );
    drop(result);
    connection.close().await?;
    Ok(())
}

async fn json_documents(connection: &mut dyn rsql_driver::Connection) -> Result<()> {
    connection
        .execute("CREATE TABLE documents (doc JSON)", ())
        .await?;
    for document in [
        Value::map(std::iter::empty().collect()),
        Value::map(
            [
                (
                    Value::String("name".into()),
                    Value::String("O'Reilly 🦀".into()),
                ),
                (
                    Value::String("nested".into()),
                    Value::map(
                        std::iter::once((
                            Value::String("values".into()),
                            Value::Array(vec![Value::Bool(true), Value::Null]),
                        ))
                        .collect(),
                    ),
                ),
            ]
            .into_iter()
            .collect(),
        ),
    ] {
        connection.execute("DELETE FROM documents", ()).await?;
        connection
            .execute("INSERT INTO documents VALUES (?)", (&document,))
            .await?;
        let mut result = connection
            .query("SELECT doc, doc IS JSON OBJECT FROM documents", ())
            .await?;
        let row = next_values(&mut result)
            .await?
            .ok_or("missing JSON document")?;
        assert!(
            row == vec![document, Value::Bool(true)],
            "unexpected JSON document: {row:?}"
        );
    }
    connection.execute("DELETE FROM documents", ()).await?;
    connection
        .execute_refs(
            "INSERT INTO documents VALUES (?)",
            &[rsql_driver::ValueRef::Json(r#"{"kind":"raw"}"#)],
        )
        .await?;
    let mut raw_res = connection
        .query("SELECT doc IS JSON OBJECT FROM documents", ())
        .await?;
    assert!(
        next_values(&mut raw_res).await? == Some(vec![Value::Bool(true)]),
        "raw ValueRef::Json should bind as JSON document in H2"
    );
    drop(raw_res);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn time_arrays() -> Result<()> {
    // H2-specific bindings also apply when using the generic JDBC driver.
    let url = format!(
        "jdbc:h2:mem:?driver=org.h2.Driver&dependency=com.h2database:h2:{}",
        rsql_driver_h2::H2_VERSION
    );
    let mut connection = rsql_driver_jdbc::Driver.connect(&url).await?;
    let time = Value::Time("12:34:56.123456789".parse()?);
    for values in [vec![time.clone(), Value::Null], vec![], vec![Value::Null]] {
        let values = Value::Array(values);
        let mut result = connection
            .query("SELECT CAST(? AS TIME(9) ARRAY)", (&values,))
            .await?;
        let row = next_values(&mut result)
            .await?
            .ok_or("missing time array")?;
        assert!(row == vec![values], "unexpected time array: {row:?}");
    }
    let values = Value::Array(vec![Value::Array(vec![time, Value::Null])]);
    let mut result = connection
        .query("SELECT CAST(? AS TIME(9) ARRAY ARRAY)", (&values,))
        .await?;
    let row = next_values(&mut result)
        .await?
        .ok_or("missing nested time array")?;
    assert!(row == vec![values], "unexpected nested time array: {row:?}");
    drop(result);
    connection.close().await?;
    Ok(())
}

async fn show_and_call_queries(connection: &mut dyn rsql_driver::Connection) -> Result<()> {
    for sql in [
        "SHOW TABLES",
        "show schemas",
        "/* columns */ SHOW COLUMNS FROM person",
        "-- version\nCALL H2VERSION()",
    ] {
        assert!(
            matches!(connection.parse_sql(sql), StatementMetadata::Query),
            "not classified as a query: {sql}"
        );
        let mut result = connection.query(sql, ()).await?;
        let row = next_values(&mut result)
            .await?
            .ok_or("missing SHOW/CALL result")?;
        if sql.contains("H2VERSION") {
            assert!(
                row == vec![Value::String(rsql_driver_h2::H2_VERSION.into())],
                "unexpected H2 version: {row:?}"
            );
        }
    }
    assert!(matches!(
        connection.parse_sql("INSERT INTO person (id) VALUES (2)"),
        StatementMetadata::DML
    ));
    Ok(())
}
