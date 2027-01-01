use indoc::indoc;
use rsql_driver::{
    Catalog, Column, Connection, ConnectionExt, ForeignKey, Index, Metadata, PrimaryKey,
    QueryResultExt, Result, Schema, Table, ValueRef, View,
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
    let mut catalogs = Vec::new();
    let sql = indoc! { r"
        SELECT
            catalog_name,
            catalog_name = current_database() AS current_catalog
        FROM
            information_schema.schemata
        GROUP BY
            catalog_name
        ORDER BY
            catalog_name
    "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let catalog_name = row.get_ref(0)?.to_string();
        let current = matches!(row.get_ref(1)?, ValueRef::Bool(true));
        catalogs.push(Catalog::new(catalog_name, current));
    }
    drop(query_result);

    for mut catalog in catalogs {
        if catalog.current() {
            retrieve_schemas(connection, &mut catalog).await?;
        }
        metadata.add(catalog);
    }

    Ok(())
}

async fn retrieve_schemas(connection: &mut dyn Connection, catalog: &mut Catalog) -> Result<()> {
    let mut schemas = Vec::new();
    let sql = indoc! { r"
        SELECT
            schema_name,
            schema_name = current_schema() AS current_schema
        FROM
            information_schema.schemata
        WHERE
            catalog_name = current_database()
        GROUP BY
            schema_name
        ORDER BY
            schema_name
    "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let schema_name = row.get_ref(0)?.to_string();
        let current = matches!(row.get_ref(1)?, ValueRef::Bool(true));
        schemas.push(Schema::new(schema_name, current));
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
    let sql = indoc! { r"
            SELECT
                c.table_name,
                c.column_name,
                c.udt_name,
                c.character_maximum_length,
                c.is_nullable,
                c.column_default
            FROM
                information_schema.columns c
                JOIN information_schema.views v
                    ON c.table_catalog = v.table_catalog
                    AND c.table_schema = v.table_schema
                    AND c.table_name = v.table_name
            WHERE
                c.table_catalog = current_database()
                AND c.table_schema = current_schema()
            ORDER BY
                c.table_name,
                c.ordinal_position
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let view_name_ref = row.get_ref(0)?;
        let column_name = row.get_ref(1)?.to_string();
        let udt_ref = row.get_ref(2)?;
        let max_len = row.get_ref(3)?;
        let column_type = if max_len.is_null() {
            udt_ref.to_string()
        } else {
            format!("{udt_ref}({max_len})")
        };
        let not_null = row.get_ref(4)?.as_str() == Some("NO");
        let default_ref = row.get_ref(5)?;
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
    let sql = indoc! { r"
            SELECT
                table_name,
                column_name,
                udt_name,
                character_maximum_length,
                is_nullable,
                column_default
            FROM
                information_schema.columns
            WHERE
                table_catalog = current_database()
                AND table_schema = current_schema()
            ORDER BY
                table_name,
                ordinal_position
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let table_name_ref = row.get_ref(0)?;
        let column_name = row.get_ref(1)?.to_string();
        let udt_ref = row.get_ref(2)?;
        let max_len = row.get_ref(3)?;
        let column_type = if max_len.is_null() {
            udt_ref.to_string()
        } else {
            format!("{udt_ref}({max_len})")
        };
        let not_null = row.get_ref(4)?.as_str() == Some("NO");
        let default_ref = row.get_ref(5)?;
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
                ist.table_name,
                i.relname AS index_name,
                a.attname AS column_name,
                ix.indisunique AS unique
            FROM
                pg_class t
                JOIN pg_index ix ON ix.indrelid = t.oid
                JOIN pg_attribute a ON a.attrelid = t.oid
                JOIN pg_class i ON i.oid = ix.indexrelid
                JOIN information_schema.tables ist ON ist.table_name = t.relname
            WHERE
                a.attnum = ANY(ix.indkey)
                AND t.relkind = 'r'
                AND ist.table_schema = current_schema()
            ORDER BY
                ist.table_name,
                index_name,
                array_position(ix.indkey, a.attnum)
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let table_name_ref = row.get_ref(0)?;
        let index_name_ref = row.get_ref(1)?;
        let column_name = row.get_ref(2)?.to_string();
        let ValueRef::Bool(unique) = row.get_ref(3)? else {
            continue;
        };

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
    let sql = indoc! {r"
            SELECT
                kcu.table_name,
                tc.constraint_name,
                kcu.column_name
            FROM
                information_schema.table_constraints tc
                JOIN information_schema.key_column_usage kcu
                    ON tc.constraint_name = kcu.constraint_name
                    AND tc.table_schema = kcu.table_schema
            WHERE
                tc.constraint_type = 'PRIMARY KEY'
                AND tc.table_schema = current_schema()
            ORDER BY
                kcu.table_name,
                tc.constraint_name,
                kcu.ordinal_position
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let table_name_ref = row.get_ref(0)?;
        let table = if let Some(name) = table_name_ref.as_str() {
            schema.get_mut(name)
        } else {
            let owned = table_name_ref.to_string();
            schema.get_mut(&owned)
        };
        let Some(table) = table else {
            continue;
        };

        if table.primary_key().is_some() {
            // Multi-column PK: already captured by first row
            continue;
        }
        let constraint_name = row.get_ref(1)?.to_string();
        let column_name = row.get_ref(2)?.to_string();
        let pk = PrimaryKey::new(constraint_name, vec![column_name], false);
        table.set_primary_key(pk);
    }

    Ok(())
}

async fn retrieve_foreign_keys(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! {r"
            SELECT
                kcu.table_name,
                tc.constraint_name,
                kcu.column_name,
                ccu.table_name AS referenced_table_name,
                ccu.column_name AS referenced_column_name
            FROM
                information_schema.table_constraints tc
                JOIN information_schema.key_column_usage kcu
                    ON tc.constraint_name = kcu.constraint_name
                    AND tc.table_schema = kcu.table_schema
                JOIN information_schema.constraint_column_usage ccu
                    ON ccu.constraint_name = tc.constraint_name
                    AND ccu.table_schema = tc.table_schema
            WHERE
                tc.constraint_type = 'FOREIGN KEY'
                AND tc.table_schema = current_schema()
            ORDER BY
                kcu.table_name,
                tc.constraint_name,
                kcu.ordinal_position
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let table_name_ref = row.get_ref(0)?;
        let table = if let Some(name) = table_name_ref.as_str() {
            schema.get_mut(name)
        } else {
            let owned = table_name_ref.to_string();
            schema.get_mut(&owned)
        };
        let Some(table) = table else {
            continue;
        };

        let constraint_name_ref = row.get_ref(1)?;
        let exists = if let Some(name) = constraint_name_ref.as_str() {
            table.get_foreign_key(name).is_some()
        } else {
            table
                .get_foreign_key(constraint_name_ref.to_string())
                .is_some()
        };
        if exists {
            // Multi-column FK: columns already captured by first row
            continue;
        }

        let constraint_name = constraint_name_ref.to_string();
        let column_name = row.get_ref(2)?.to_string();
        let referenced_table = row.get_ref(3)?.to_string();
        let referenced_column = row.get_ref(4)?.to_string();

        let fk = ForeignKey::new(
            constraint_name,
            vec![column_name],
            referenced_table,
            vec![referenced_column],
            false,
        );
        table.add_foreign_key(fk);
    }

    Ok(())
}

#[cfg(not(target_os = "windows"))]
#[cfg(test)]
mod test {
    use super::*;
    use rsql_driver::Driver;

    const DATABASE_URL: &str = "postgresql://?embedded=true";

    #[tokio::test]
    async fn test_schema() -> Result<()> {
        let driver = crate::Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute(
                r"
                    CREATE TABLE contacts (
                        id INT4 NOT NULL PRIMARY KEY,
                        email VARCHAR(20) NULL UNIQUE
                    )
                ",
                (),
            )
            .await?;
        let _ = connection
            .execute(
                r"
                    CREATE TABLE users (
                        id INT4 NOT NULL PRIMARY KEY,
                        email VARCHAR(20) NULL UNIQUE
                    )
                ",
                (),
            )
            .await?;
        let _ = connection
            .execute("CREATE INDEX users_emails ON users (id, email)", ())
            .await?;

        let metadata = connection.metadata().await?;
        assert_eq!(metadata.catalogs().len(), 1);
        let catalog = metadata.current_catalog().expect("catalog");
        assert_eq!(catalog.schemas().len(), 4);
        let schema = catalog.current_schema().expect("schema");
        assert_eq!(schema.tables().len(), 2);

        let contacts_table = schema.get("contacts").expect("contacts table");
        assert_eq!(contacts_table.name(), "contacts");
        assert_eq!(contacts_table.columns().len(), 2);
        let id_column = contacts_table.get_column("id").expect("id column");
        assert_eq!(id_column.name(), "id");
        assert_eq!(id_column.data_type(), "int4");
        assert!(id_column.not_null());
        assert_eq!(id_column.default(), None);
        let email_column = contacts_table.get_column("email").expect("email column");
        assert_eq!(email_column.name(), "email");
        assert_eq!(email_column.data_type(), "varchar(20)");
        assert!(!email_column.not_null());
        assert_eq!(email_column.default(), None);

        assert_eq!(contacts_table.indexes().len(), 2);
        let primary_key_index = contacts_table.get_index("contacts_pkey").expect("index");
        assert_eq!(primary_key_index.name(), "contacts_pkey");
        assert_eq!(primary_key_index.columns(), ["id"]);
        assert!(primary_key_index.unique());
        let pk = contacts_table.primary_key().expect("primary key");
        assert_eq!(pk.name(), "contacts_pkey");
        assert_eq!(pk.columns(), &["id".to_string()]);
        assert!(!pk.inferred());
        let email_index = contacts_table
            .get_index("contacts_email_key")
            .expect("index");
        assert_eq!(email_index.name(), "contacts_email_key");
        assert_eq!(email_index.columns(), ["email"]);
        assert!(email_index.unique());

        let users_table = schema.get("users").expect("users table");
        assert_eq!(users_table.name(), "users");
        assert_eq!(users_table.columns().len(), 2);
        let id_column = users_table.get_column("id").expect("id column");
        assert_eq!(id_column.name(), "id");
        assert_eq!(id_column.data_type(), "int4");
        assert!(id_column.not_null());
        assert_eq!(id_column.default(), None);
        let email_column = users_table.get_column("email").expect("email column");
        assert_eq!(email_column.name(), "email");
        assert_eq!(email_column.data_type(), "varchar(20)");
        assert!(!email_column.not_null());
        assert_eq!(email_column.default(), None);

        assert_eq!(users_table.indexes().len(), 3);
        let primary_key_index = users_table.get_index("users_pkey").expect("index");
        assert_eq!(primary_key_index.name(), "users_pkey");
        assert_eq!(primary_key_index.columns(), ["id"]);
        assert!(primary_key_index.unique());
        let pk = users_table.primary_key().expect("primary key");
        assert_eq!(pk.name(), "users_pkey");
        assert_eq!(pk.columns(), &["id".to_string()]);
        assert!(!pk.inferred());
        let email_index = users_table.get_index("users_email_key").expect("index");
        assert_eq!(email_index.name(), "users_email_key");
        assert_eq!(email_index.columns(), ["email"]);
        assert!(email_index.unique());
        let users_emails_index = users_table.get_index("users_emails").expect("index");
        assert_eq!(users_emails_index.name(), "users_emails");
        assert_eq!(users_emails_index.columns(), ["id", "email"]);
        assert!(!users_emails_index.unique());

        connection.close().await?;
        Ok(())
    }

    fn mock_pg_result(
        cols: &[&str],
        rows: Vec<Vec<rsql_driver::Value>>,
    ) -> rsql_driver::MemoryQueryResult {
        rsql_driver::MemoryQueryResult::new(cols.iter().map(|c| (*c).to_string()).collect(), rows)
    }

    fn mock_pg_views() -> rsql_driver::MemoryQueryResult {
        use rsql_driver::Value;
        mock_pg_result(
            &[
                "table_name",
                "column_name",
                "udt_name",
                "character_maximum_length",
                "is_nullable",
                "column_default",
            ],
            vec![
                vec![
                    Value::String("v_users".to_string()),
                    Value::String("id".to_string()),
                    Value::String("int4".to_string()),
                    Value::Null,
                    Value::String("NO".to_string()),
                    Value::Null,
                ],
                vec![
                    Value::String("v_users".to_string()),
                    Value::String("email".to_string()),
                    Value::String("varchar".to_string()),
                    Value::I32(100),
                    Value::String("YES".to_string()),
                    Value::String("'x'".to_string()),
                ],
                vec![
                    Value::I32(99),
                    Value::String("a".to_string()),
                    Value::String("int4".to_string()),
                    Value::Null,
                    Value::String("NO".to_string()),
                    Value::Null,
                ],
                vec![
                    Value::I32(99),
                    Value::String("b".to_string()),
                    Value::String("text".to_string()),
                    Value::Null,
                    Value::String("YES".to_string()),
                    Value::Null,
                ],
            ],
        )
    }

    fn mock_pg_tables() -> rsql_driver::MemoryQueryResult {
        use rsql_driver::Value;
        mock_pg_result(
            &[
                "table_name",
                "column_name",
                "udt_name",
                "character_maximum_length",
                "is_nullable",
                "column_default",
            ],
            vec![
                vec![
                    Value::String("users".to_string()),
                    Value::String("id".to_string()),
                    Value::String("int4".to_string()),
                    Value::Null,
                    Value::String("NO".to_string()),
                    Value::Null,
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("email".to_string()),
                    Value::String("varchar".to_string()),
                    Value::I32(255),
                    Value::String("YES".to_string()),
                    Value::String("'guest'".to_string()),
                ],
                vec![
                    Value::I32(42),
                    Value::String("k".to_string()),
                    Value::String("int4".to_string()),
                    Value::Null,
                    Value::String("NO".to_string()),
                    Value::Null,
                ],
                vec![
                    Value::I32(42),
                    Value::String("v".to_string()),
                    Value::String("text".to_string()),
                    Value::Null,
                    Value::String("YES".to_string()),
                    Value::Null,
                ],
            ],
        )
    }

    fn mock_pg_indexes() -> rsql_driver::MemoryQueryResult {
        use rsql_driver::Value;
        mock_pg_result(
            &["table_name", "index_name", "column_name", "unique"],
            vec![
                vec![
                    Value::String("users".to_string()),
                    Value::String("idx_bad_bool".to_string()),
                    Value::String("id".to_string()),
                    Value::I32(1),
                ],
                vec![
                    Value::String("missing".to_string()),
                    Value::String("idx_missing".to_string()),
                    Value::String("id".to_string()),
                    Value::Bool(true),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("idx_users_email".to_string()),
                    Value::String("email".to_string()),
                    Value::Bool(true),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("idx_users_email".to_string()),
                    Value::String("id".to_string()),
                    Value::Bool(true),
                ],
                vec![
                    Value::I32(42),
                    Value::I32(7),
                    Value::String("k".to_string()),
                    Value::Bool(false),
                ],
                vec![
                    Value::I32(42),
                    Value::I32(7),
                    Value::String("v".to_string()),
                    Value::Bool(false),
                ],
            ],
        )
    }

    fn mock_pg_pks_and_fks(is_pk: bool) -> rsql_driver::MemoryQueryResult {
        use rsql_driver::Value;
        if is_pk {
            mock_pg_result(
                &["table_name", "constraint_name", "column_name"],
                vec![
                    vec![
                        Value::String("missing".to_string()),
                        Value::String("pk_m".to_string()),
                        Value::String("id".to_string()),
                    ],
                    vec![
                        Value::String("users".to_string()),
                        Value::String("users_pkey".to_string()),
                        Value::String("id".to_string()),
                    ],
                    vec![
                        Value::String("users".to_string()),
                        Value::String("users_pkey".to_string()),
                        Value::String("email".to_string()),
                    ],
                    vec![
                        Value::I32(42),
                        Value::String("pk_42".to_string()),
                        Value::String("k".to_string()),
                    ],
                ],
            )
        } else {
            mock_pg_result(
                &[
                    "table_name",
                    "constraint_name",
                    "column_name",
                    "referenced_table_name",
                    "referenced_column_name",
                ],
                vec![
                    vec![
                        Value::String("missing".to_string()),
                        Value::String("fk_m".to_string()),
                        Value::String("id".to_string()),
                        Value::String("orgs".to_string()),
                        Value::String("id".to_string()),
                    ],
                    vec![
                        Value::String("users".to_string()),
                        Value::String("fk_users_orgs".to_string()),
                        Value::String("id".to_string()),
                        Value::String("orgs".to_string()),
                        Value::String("id".to_string()),
                    ],
                    vec![
                        Value::String("users".to_string()),
                        Value::String("fk_users_orgs".to_string()),
                        Value::String("email".to_string()),
                        Value::String("orgs".to_string()),
                        Value::String("email".to_string()),
                    ],
                    vec![
                        Value::I32(42),
                        Value::I32(88),
                        Value::String("k".to_string()),
                        Value::String("users".to_string()),
                        Value::String("id".to_string()),
                    ],
                    vec![
                        Value::I32(42),
                        Value::I32(88),
                        Value::String("v".to_string()),
                        Value::String("users".to_string()),
                        Value::String("email".to_string()),
                    ],
                ],
            )
        }
    }

    #[tokio::test]
    async fn test_metadata_all_branches_via_mock() -> Result<()> {
        use rsql_driver::{MockConnection, Value};

        let mut mock = MockConnection::new();
        mock.expect_query().returning(|sql, _params| {
            let result = if sql.contains("current_catalog") {
                mock_pg_result(
                    &["catalog_name", "current_catalog"],
                    vec![
                        vec![Value::String("mydb".to_string()), Value::Bool(true)],
                        vec![Value::String("otherdb".to_string()), Value::Bool(false)],
                    ],
                )
            } else if sql.contains("current_schema") && sql.contains("information_schema.schemata")
            {
                mock_pg_result(
                    &["schema_name", "current_schema"],
                    vec![
                        vec![Value::String("public".to_string()), Value::Bool(true)],
                        vec![Value::String("other".to_string()), Value::Bool(false)],
                    ],
                )
            } else if sql.contains("JOIN information_schema.views") {
                mock_pg_views()
            } else if sql.contains("information_schema.columns") {
                mock_pg_tables()
            } else if sql.contains("pg_index") {
                mock_pg_indexes()
            } else if sql.contains("PRIMARY KEY") {
                mock_pg_pks_and_fks(true)
            } else {
                mock_pg_pks_and_fks(false)
            };
            Ok(Box::pin(result))
        });

        let metadata = get_metadata(&mut mock).await?;
        let other_catalog = metadata.get("otherdb").expect("non-current catalog");
        assert_eq!(other_catalog.schemas().len(), 0);
        let schema = metadata.current_catalog().and_then(Catalog::current_schema);
        assert!(schema.is_some());
        if let Some(schema) = schema {
            assert_eq!(schema.tables().len(), 2);
            assert_eq!(schema.views().len(), 2);
            if let Some(users) = schema.get("users") {
                assert_eq!(users.columns().len(), 2);
                assert!(users.get_index("idx_users_email").is_some());
                assert!(users.primary_key().is_some());
                assert!(users.get_foreign_key("fk_users_orgs").is_some());
            }
            if let Some(num_table) = schema.get("42") {
                assert!(num_table.get_index("7").is_some());
                assert!(num_table.primary_key().is_some());
                assert!(num_table.get_foreign_key("88").is_some());
            }
            assert!(schema.get_view("v_users").is_some());
            assert!(schema.get_view("99").is_some());
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_views_foreign_keys_and_defaults() -> Result<()> {
        let driver = crate::Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute(
                "CREATE TABLE parents (\
                    id INT4 NOT NULL PRIMARY KEY, \
                    label VARCHAR(30) DEFAULT 'none'\
                )",
                (),
            )
            .await?;
        let _ = connection
            .execute(
                "CREATE TABLE children (\
                    id INT4 NOT NULL, \
                    seq INT4 NOT NULL, \
                    parent_id INT4 REFERENCES parents(id), \
                    PRIMARY KEY (id, seq)\
                )",
                (),
            )
            .await?;
        let _ = connection
            .execute(
                "CREATE VIEW parent_labels AS SELECT id, label FROM parents",
                (),
            )
            .await?;

        let metadata = connection.metadata().await?;
        let schema = metadata
            .current_catalog()
            .expect("catalog")
            .current_schema()
            .expect("schema");

        let parents = schema.get("parents").expect("parents");
        assert!(
            parents
                .get_column("label")
                .and_then(Column::default)
                .is_some()
        );

        let children = schema.get("children").expect("children");
        assert_eq!(children.foreign_keys().len(), 1);
        assert!(children.primary_key().is_some());

        let view = schema.get_view("parent_labels").expect("view");
        assert_eq!(view.columns().len(), 2);

        connection.close().await?;
        Ok(())
    }
}
