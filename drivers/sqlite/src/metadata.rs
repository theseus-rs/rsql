use indoc::indoc;
use rsql_driver::{
    Catalog, Column, Connection, ConnectionExt, ForeignKey, Index, Metadata, PrimaryKey,
    QueryResultExt, Result, Schema, Table, View,
};

/// Retrieves the metadata from the database.
///
/// # Errors
/// Returns an error if retrieving the metadata fails.
pub async fn get_metadata(connection: &mut dyn Connection) -> Result<Metadata> {
    let mut metadata = Metadata::with_dialect(connection.dialect());

    retrieve_catalogs(connection, &mut metadata).await?;

    Ok(metadata)
}

async fn retrieve_catalogs(connection: &mut dyn Connection, metadata: &mut Metadata) -> Result<()> {
    let mut catalogs = vec![Catalog::new("default", true)];
    catalogs.sort_by_key(|catalog| catalog.name().to_ascii_lowercase());

    for mut catalog in catalogs {
        retrieve_schemas(connection, &mut catalog).await?;
        metadata.add(catalog);
    }

    Ok(())
}

async fn retrieve_schemas(connection: &mut dyn Connection, catalog: &mut Catalog) -> Result<()> {
    let mut schemas = Vec::new();
    let sql = indoc! { "SELECT name FROM pragma_database_list ORDER BY name" };
    let mut query_result = connection.query(sql, &[]).await?;

    while let Some(row) = query_result.next().await? {
        let database_name = row.get_ref(0)?.to_string();
        let current = database_name == "main";
        schemas.push(Schema::new(database_name, current));
    }
    drop(query_result);

    for mut schema in schemas {
        if schema.current() {
            retrieve_tables(connection, &mut schema).await?;
            retrieve_views(connection, &mut schema).await?;
            retrieve_indexes(connection, &mut schema).await?;
            retrieve_primary_keys(connection, &mut schema).await?;
            retrieve_foreign_keys(connection, &mut schema).await?;
        }
        catalog.add(schema);
    }

    Ok(())
}

async fn retrieve_views(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! { r#"
            SELECT
                m.name AS view_name,
                p.name AS column_name,
                p.type AS column_type,
                p."notnull" AS not_null,
                p.dflt_value AS default_value
            FROM
                sqlite_master m
                LEFT OUTER JOIN pragma_table_info((m.name)) p ON m.name <> p.name
            WHERE
                m.type = 'view'
            ORDER BY
                view_name,
                p.cid,
                column_name
        "#};
    let mut query_result = connection.query(sql, &[]).await?;

    while let Some(row) = query_result.next().await? {
        let view_name_ref = row.get_ref(0)?;
        let column_name = row.get_ref(1)?.to_string();
        let column_type = row.get_ref(2)?.to_string();
        let not_null_ref = row.get_ref(3)?;
        let not_null = not_null_ref
            .as_i64()
            .map_or_else(|| not_null_ref.to_string() == "1", |v| v == 1);
        let default_ref = row.get_ref(4)?;
        let default_value = (!default_ref.is_null()).then(|| default_ref.to_string());

        let column = Column::new(column_name, column_type, not_null, default_value);
        if let Some(view_name) = view_name_ref.as_str() {
            if let Some(view) = schema.get_view_mut(view_name) {
                view.add_column(column);
            } else {
                let mut view = View::new(view_name);
                view.add_column(column);
                schema.add_view(view);
            }
        } else {
            let view_name = view_name_ref.to_string();
            if let Some(view) = schema.get_view_mut(&view_name) {
                view.add_column(column);
            } else {
                let mut view = View::new(view_name);
                view.add_column(column);
                schema.add_view(view);
            }
        }
    }

    Ok(())
}

async fn retrieve_tables(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! { r#"
            SELECT
                m.name AS table_name,
                p.name AS column_name,
                p.type AS column_type,
                p."notnull" AS not_null,
                p.dflt_value AS default_value
            FROM
                sqlite_master m
                LEFT OUTER JOIN pragma_table_info((m.name)) p ON m.name <> p.name
            WHERE
                m.type = 'table'
            ORDER BY
                table_name,
                p.cid,
                column_name
        "#};
    let mut query_result = connection.query(sql, &[]).await?;

    while let Some(row) = query_result.next().await? {
        let table_name_ref = row.get_ref(0)?;
        let column_name = row.get_ref(1)?.to_string();
        let column_type = row.get_ref(2)?.to_string();
        let not_null_ref = row.get_ref(3)?;
        let not_null = not_null_ref
            .as_i64()
            .map_or_else(|| not_null_ref.to_string() == "1", |v| v == 1);
        let default_ref = row.get_ref(4)?;
        let default_value = (!default_ref.is_null()).then(|| default_ref.to_string());

        let column = Column::new(column_name, column_type, not_null, default_value);
        if let Some(table_name) = table_name_ref.as_str() {
            if let Some(table) = schema.get_mut(table_name) {
                table.add_column(column);
            } else {
                let mut table = Table::new(table_name);
                table.add_column(column);
                schema.add(table);
            }
        } else {
            let table_name = table_name_ref.to_string();
            if let Some(table) = schema.get_mut(&table_name) {
                table.add_column(column);
            } else {
                let mut table = Table::new(table_name);
                table.add_column(column);
                schema.add(table);
            }
        }
    }

    Ok(())
}

async fn retrieve_indexes(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! {r"
            SELECT
                m.tbl_name AS table_name,
                il.name AS index_name,
                ii.name AS column_name,
                il.[unique]
            FROM
                sqlite_master AS m,
                pragma_index_list(m.name) AS il,
                pragma_index_info(il.name) AS ii
            WHERE
                m.type = 'table'
            GROUP BY
                m.tbl_name,
                il.name,
                ii.name
            ORDER BY
                index_name,
                il.seq,
                ii.seqno
        "};
    let mut query_result = connection.query(sql, &[]).await?;

    while let Some(row) = query_result.next().await? {
        let table_name_ref = row.get_ref(0)?;
        let index_name_ref = row.get_ref(1)?;
        let column_name = row.get_ref(2)?.to_string();
        let unique_ref = row.get_ref(3)?;
        let unique = unique_ref
            .as_i64()
            .map_or_else(|| unique_ref.to_string() == "1", |v| v == 1);

        let table = if let Some(name) = table_name_ref.as_str() {
            schema.get_mut(name)
        } else {
            let owned = table_name_ref.to_string();
            schema.get_mut(&owned)
        };
        let Some(table) = table else {
            continue;
        };

        if let Some(index_name) = index_name_ref.as_str() {
            if let Some(index) = table.get_index_mut(index_name) {
                index.add_column(column_name);
            } else {
                let index = Index::new(index_name.to_string(), vec![column_name], unique);
                table.add_index(index);
            }
        } else {
            let index_name = index_name_ref.to_string();
            if let Some(index) = table.get_index_mut(&index_name) {
                index.add_column(column_name);
            } else {
                let index = Index::new(index_name, vec![column_name], unique);
                table.add_index(index);
            }
        }
    }

    Ok(())
}

async fn retrieve_primary_keys(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let table_names: Vec<String> = schema.tables().map(|t| t.name().to_string()).collect();

    for table_name in table_names {
        let sql = "SELECT name, pk FROM pragma_table_info(?) WHERE pk > 0 ORDER BY pk";
        let mut query_result = connection.query(sql, &[&table_name]).await?;
        let mut pk_columns = Vec::new();

        while let Some(row) = query_result.next().await? {
            let column_name = row.get_ref(0)?.to_string();
            pk_columns.push(column_name);
        }
        drop(query_result);

        if !pk_columns.is_empty()
            && let Some(table) = schema.get_mut(&table_name)
        {
            let pk_name = format!("{table_name}_pkey");
            let pk = PrimaryKey::new(pk_name, pk_columns, false);
            table.set_primary_key(pk);
        }
    }

    Ok(())
}

async fn retrieve_foreign_keys(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let table_names: Vec<String> = schema.tables().map(|t| t.name().to_string()).collect();

    for table_name in table_names {
        let sql = "SELECT * FROM pragma_foreign_key_list(?)";
        let mut query_result = connection.query(sql, &[&table_name]).await?;

        while let Some(row) = query_result.next().await? {
            let id = row.get_ref(0)?.to_string();
            let referenced_table = row.get_ref(2)?.to_string();
            let from_column = row.get_ref(3)?.to_string();
            let to_column = row.get_ref(4)?.to_string();

            let fk_name = format!("{table_name}_{from_column}_fk_{id}");

            if let Some(table) = schema.get_mut(&table_name) {
                let fk = ForeignKey::new(
                    fk_name,
                    vec![from_column],
                    referenced_table,
                    vec![to_column],
                    false,
                );
                table.add_foreign_key(fk);
            }
        }
        drop(query_result);
    }

    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use rsql_driver::Driver;

    const DATABASE_URL: &str = "sqlite://";

    #[tokio::test]
    async fn test_schema() -> Result<()> {
        let driver = crate::Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute(
                r"
                    CREATE TABLE contacts (
                        id INTEGER NOT NULL PRIMARY KEY,
                        email VARCHAR(20) NULL UNIQUE
                    )
                ",
                &[],
            )
            .await?;
        let _ = connection
            .execute(
                r"
                    CREATE TABLE users (
                        id INTEGER NOT NULL PRIMARY KEY,
                        email VARCHAR(20) NULL UNIQUE
                    )
                ",
                &[],
            )
            .await?;

        let metadata = connection.metadata().await?;
        assert_eq!(metadata.catalogs().len(), 1);
        let catalog = metadata.current_catalog().expect("catalog");
        assert_eq!(catalog.schemas().len(), 1);
        let schema = catalog.current_schema().expect("schema");
        assert_eq!(schema.tables().len(), 2);

        let contacts_table = schema.get("contacts").expect("contacts table");
        assert_eq!(contacts_table.name(), "contacts");
        assert_eq!(contacts_table.columns().len(), 2);
        let id_column = contacts_table.get_column("id").expect("id column");
        assert_eq!(id_column.name(), "id");
        assert_eq!(id_column.data_type(), "INTEGER");
        assert!(id_column.not_null());
        assert_eq!(id_column.default(), None);
        let email_column = contacts_table.get_column("email").expect("email column");
        assert_eq!(email_column.name(), "email");
        assert_eq!(email_column.data_type(), "VARCHAR(20)");
        assert!(!email_column.not_null());
        assert_eq!(email_column.default(), None);

        assert_eq!(contacts_table.indexes().len(), 1);
        let email_index = contacts_table
            .get_index("sqlite_autoindex_contacts_1")
            .expect("index");
        assert_eq!(email_index.name(), "sqlite_autoindex_contacts_1");
        assert_eq!(email_index.columns(), ["email"]);
        assert!(email_index.unique());
        let pk = contacts_table.primary_key().expect("primary key");
        assert_eq!(pk.name(), "contacts_pkey");
        assert_eq!(pk.columns(), &["id".to_string()]);
        assert!(!pk.inferred());

        let users_table = schema.get("users").expect("users table");
        assert_eq!(users_table.name(), "users");
        assert_eq!(users_table.columns().len(), 2);
        let id_column = users_table.get_column("id").expect("id column");
        assert_eq!(id_column.name(), "id");
        assert_eq!(id_column.data_type(), "INTEGER");
        assert!(id_column.not_null());
        assert_eq!(id_column.default(), None);
        let email_column = users_table.get_column("email").expect("email column");
        assert_eq!(email_column.name(), "email");
        assert_eq!(email_column.data_type(), "VARCHAR(20)");
        assert!(!email_column.not_null());
        assert_eq!(email_column.default(), None);

        assert_eq!(users_table.indexes().len(), 1);
        let email_index = users_table
            .get_index("sqlite_autoindex_users_1")
            .expect("index");
        assert_eq!(email_index.name(), "sqlite_autoindex_users_1");
        assert_eq!(email_index.columns(), ["email"]);
        assert!(email_index.unique());
        let pk = users_table.primary_key().expect("primary key");
        assert_eq!(pk.name(), "users_pkey");
        assert_eq!(pk.columns(), &["id".to_string()]);
        assert!(!pk.inferred());

        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_views() -> Result<()> {
        let driver = crate::Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute(
                r"
                    CREATE TABLE users (
                        id INTEGER NOT NULL PRIMARY KEY,
                        email VARCHAR(20) NULL UNIQUE
                    )
                ",
                &[],
            )
            .await?;
        let _ = connection
            .execute(
                r"
                    CREATE VIEW active_users AS
                        SELECT id, email FROM users
                ",
                &[],
            )
            .await?;

        let metadata = connection.metadata().await?;
        let catalog = metadata.current_catalog().expect("catalog");
        let schema = catalog.current_schema().expect("schema");
        assert_eq!(schema.tables().len(), 1);
        assert_eq!(schema.views().len(), 1);

        let view = schema.get_view("active_users").expect("active_users view");
        assert_eq!(view.name(), "active_users");
        assert_eq!(view.columns().len(), 2);
        let id_column = view.get_column("id").expect("id column");
        assert_eq!(id_column.name(), "id");
        let email_column = view.get_column("email").expect("email column");
        assert_eq!(email_column.name(), "email");

        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_foreign_keys_composite_index_and_defaults() -> Result<()> {
        let driver = crate::Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute(
                r"
                    CREATE TABLE orgs (
                        id INTEGER NOT NULL PRIMARY KEY,
                        name TEXT NOT NULL DEFAULT 'acme'
                    )
                ",
                &[],
            )
            .await?;
        let _ = connection
            .execute(
                r"
                    CREATE TABLE members (
                        org_id INTEGER NOT NULL,
                        user_id INTEGER NOT NULL,
                        email TEXT DEFAULT 'none',
                        PRIMARY KEY (org_id, user_id),
                        FOREIGN KEY (org_id) REFERENCES orgs(id)
                    )
                ",
                &[],
            )
            .await?;
        let _ = connection
            .execute(
                "CREATE INDEX idx_members_composite ON members (email, user_id)",
                &[],
            )
            .await?;

        let metadata = connection.metadata().await?;
        let schema = metadata.current_catalog().and_then(Catalog::current_schema);
        assert!(schema.is_some());
        if let Some(schema) = schema {
            let orgs = schema.get("orgs");
            assert!(orgs.is_some());
            if let Some(orgs) = orgs {
                assert_eq!(
                    orgs.get_column("name").and_then(Column::default),
                    Some("'acme'")
                );
            }
            let members = schema.get("members");
            assert!(members.is_some());
            if let Some(members) = members {
                assert_eq!(
                    members.primary_key().map(PrimaryKey::columns),
                    Some(&["org_id".to_string(), "user_id".to_string()][..])
                );
                assert_eq!(
                    members
                        .get_index("idx_members_composite")
                        .map(Index::columns),
                    Some(&["email".to_string(), "user_id".to_string()][..])
                );
                assert_eq!(members.foreign_keys().count(), 1);
            }
        }

        connection.close().await?;
        Ok(())
    }

    fn mock_sqlite_result(
        cols: &[&str],
        rows: Vec<Vec<rsql_driver::Value>>,
    ) -> rsql_driver::MemoryQueryResult {
        rsql_driver::MemoryQueryResult::new(cols.iter().map(|c| (*c).to_string()).collect(), rows)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "mock metadata test builds fixtures for all SQLite metadata queries"
    )]
    #[tokio::test]
    async fn test_metadata_non_str_fallbacks_via_mock() -> Result<()> {
        use rsql_driver::{MockConnection, Value};

        let mut mock = MockConnection::new();
        mock.expect_query().returning(|sql, _params| {
            let result = if sql.contains("pragma_database_list") {
                mock_sqlite_result(
                    &["name"],
                    vec![
                        vec![Value::String("main".to_string())],
                        vec![Value::String("temp".to_string())],
                    ],
                )
            } else if sql.contains("m.type = 'view'") {
                mock_sqlite_result(
                    &[
                        "view_name",
                        "column_name",
                        "column_type",
                        "not_null",
                        "default_value",
                    ],
                    vec![
                        vec![
                            Value::I32(10),
                            Value::String("a".to_string()),
                            Value::String("INT".to_string()),
                            Value::String("1".to_string()),
                            Value::Null,
                        ],
                        vec![
                            Value::I32(10),
                            Value::String("b".to_string()),
                            Value::String("TEXT".to_string()),
                            Value::String("0".to_string()),
                            Value::String("'x'".to_string()),
                        ],
                    ],
                )
            } else if sql.contains("m.type = 'table'") && sql.contains("pragma_table_info") {
                mock_sqlite_result(
                    &[
                        "table_name",
                        "column_name",
                        "column_type",
                        "not_null",
                        "default_value",
                    ],
                    vec![
                        vec![
                            Value::I32(42),
                            Value::String("id".to_string()),
                            Value::String("INT".to_string()),
                            Value::String("1".to_string()),
                            Value::Null,
                        ],
                        vec![
                            Value::I32(42),
                            Value::String("val".to_string()),
                            Value::String("TEXT".to_string()),
                            Value::String("0".to_string()),
                            Value::Null,
                        ],
                    ],
                )
            } else if sql.contains("pragma_index_list") {
                mock_sqlite_result(
                    &["table_name", "index_name", "column_name", "unique"],
                    vec![
                        vec![
                            Value::String("missing".to_string()),
                            Value::String("idx_missing".to_string()),
                            Value::String("x".to_string()),
                            Value::I64(1),
                        ],
                        vec![
                            Value::I32(42),
                            Value::I32(7),
                            Value::String("id".to_string()),
                            Value::String("1".to_string()),
                        ],
                        vec![
                            Value::I32(42),
                            Value::I32(7),
                            Value::String("val".to_string()),
                            Value::String("1".to_string()),
                        ],
                    ],
                )
            } else {
                mock_sqlite_result(&["name"], vec![])
            };
            Ok(Box::pin(result))
        });

        let metadata = get_metadata(&mut mock).await?;
        let schema = metadata.current_catalog().and_then(Catalog::current_schema);
        assert!(schema.is_some());
        if let Some(schema) = schema {
            assert!(schema.get("42").is_some());
            assert!(schema.get_view("10").is_some());
            if let Some(table) = schema.get("42") {
                assert_eq!(
                    table.get_index("7").map(Index::columns),
                    Some(&["id".to_string(), "val".to_string()][..])
                );
            }
        }
        Ok(())
    }
}
