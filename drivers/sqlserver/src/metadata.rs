use indoc::indoc;
use rsql_driver::{
    Catalog, Column, Connection, ConnectionExt, ForeignKey, Index, Metadata, PrimaryKey,
    QueryResultExt, Result, Schema, Table, ValueRef, View,
};

pub(crate) async fn get_metadata(connection: &mut dyn Connection) -> Result<Metadata> {
    let mut metadata = Metadata::with_dialect(connection.dialect());

    retrieve_catalogs(connection, &mut metadata).await?;

    Ok(metadata)
}

async fn retrieve_catalogs(connection: &mut dyn Connection, metadata: &mut Metadata) -> Result<()> {
    let mut catalogs = vec![];
    let sql = indoc! { r"
        SELECT
            name,
            CASE
                WHEN name = DB_NAME() THEN CAST(1 AS BIT)
                ELSE CAST(0 AS BIT)
            END AS current_database
        FROM
            sys.databases;
    "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let Ok(name) = row.get_ref(0) else {
            continue;
        };
        let catalog_name = name.to_string();
        let current = matches!(row.get_ref(1), Ok(ValueRef::Bool(true)));
        let catalog = Catalog::new(catalog_name, current);
        catalogs.push(catalog);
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
    let mut schemas = vec![];
    let sql = indoc! { r"
        SELECT
            name,
            CASE
                WHEN name = SCHEMA_NAME() THEN CAST(1 AS BIT)
                ELSE CAST(0 AS BIT)
            END AS current_schema
        FROM
            sys.schemas;
    "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let Ok(name) = row.get_ref(0) else {
            continue;
        };
        let schema_name = name.to_string();
        let current = matches!(row.get_ref(1), Ok(ValueRef::Bool(true)));
        let schema = Schema::new(schema_name, current);
        schemas.push(schema);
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

fn format_column_type(data_type_ref: &ValueRef<'_>, char_max_len: &ValueRef<'_>) -> String {
    if char_max_len.is_null() {
        data_type_ref.to_string()
    } else if matches!(
        char_max_len,
        ValueRef::I16(-1) | ValueRef::I32(-1) | ValueRef::I64(-1)
    ) || char_max_len.as_str() == Some("-1")
    {
        format!("{data_type_ref}(MAX)")
    } else {
        format!("{data_type_ref}({char_max_len})")
    }
}

async fn retrieve_views(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! { r"
            SELECT
                c.TABLE_NAME,
                c.COLUMN_NAME,
                c.DATA_TYPE,
                c.CHARACTER_MAXIMUM_LENGTH,
                c.IS_NULLABLE,
                c.COLUMN_DEFAULT
            FROM
                INFORMATION_SCHEMA.COLUMNS c
                JOIN INFORMATION_SCHEMA.VIEWS v
                    ON c.TABLE_CATALOG = v.TABLE_CATALOG
                    AND c.TABLE_SCHEMA = v.TABLE_SCHEMA
                    AND c.TABLE_NAME = v.TABLE_NAME
            WHERE
                c.TABLE_SCHEMA = SCHEMA_NAME()
            ORDER BY
                c.TABLE_NAME,
                c.ORDINAL_POSITION
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let Ok(view_name_ref) = row.get_ref(0) else {
            continue;
        };
        let view_name = view_name_ref.to_string();
        let Ok(column_name_ref) = row.get_ref(1) else {
            continue;
        };
        let column_name = column_name_ref.to_string();
        let Ok(data_type_ref) = row.get_ref(2) else {
            continue;
        };
        let character_maximum_length = row.get_ref(3).unwrap_or(ValueRef::Null);
        let column_type = format_column_type(&data_type_ref, &character_maximum_length);
        let Ok(is_nullable_ref) = row.get_ref(4) else {
            continue;
        };
        let not_null =
            is_nullable_ref.as_str() == Some("NO") || is_nullable_ref.to_string() == "NO";
        let Ok(default_ref) = row.get_ref(5) else {
            continue;
        };
        let default_value = (!default_ref.is_null()).then(|| default_ref.to_string());

        let column = Column::new(column_name, column_type, not_null, default_value);
        if let Some(view) = schema.get_view_mut(&view_name) {
            view.add_column(column);
        } else {
            let mut view = View::new(view_name);
            view.add_column(column);
            schema.add_view(view);
        }
    }

    Ok(())
}

async fn retrieve_tables(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! { r"
            SELECT
                c.TABLE_NAME,
                c.COLUMN_NAME,
                c.DATA_TYPE,
                c.CHARACTER_MAXIMUM_LENGTH,
                c.IS_NULLABLE,
                c.COLUMN_DEFAULT
            FROM
                INFORMATION_SCHEMA.COLUMNS c
                JOIN INFORMATION_SCHEMA.TABLES t
                    ON c.TABLE_CATALOG = t.TABLE_CATALOG
                    AND c.TABLE_SCHEMA = t.TABLE_SCHEMA
                    AND c.TABLE_NAME = t.TABLE_NAME
            WHERE
                t.TABLE_TYPE = 'BASE TABLE'
                AND c.TABLE_SCHEMA = SCHEMA_NAME()
            ORDER BY
                c.TABLE_NAME,
                c.ORDINAL_POSITION
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let Ok(table_name_ref) = row.get_ref(0) else {
            continue;
        };
        let table_name = table_name_ref.to_string();
        let Ok(column_name_ref) = row.get_ref(1) else {
            continue;
        };
        let column_name = column_name_ref.to_string();
        let Ok(data_type_ref) = row.get_ref(2) else {
            continue;
        };
        let character_maximum_length = row.get_ref(3).unwrap_or(ValueRef::Null);
        let column_type = format_column_type(&data_type_ref, &character_maximum_length);
        let Ok(is_nullable_ref) = row.get_ref(4) else {
            continue;
        };
        let not_null =
            is_nullable_ref.as_str() == Some("NO") || is_nullable_ref.to_string() == "NO";
        let Ok(default_ref) = row.get_ref(5) else {
            continue;
        };
        let default_value = (!default_ref.is_null()).then(|| default_ref.to_string());

        let column = Column::new(column_name, column_type, not_null, default_value);
        if let Some(table) = schema.get_mut(&table_name) {
            table.add_column(column);
        } else {
            let mut table = Table::new(table_name);
            table.add_column(column);
            schema.add(table);
        }
    }

    Ok(())
}

async fn retrieve_indexes(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! {r"
            SELECT
                t.name AS table_name,
                i.name AS index_name,
                c.name AS column_name,
                i.is_unique
            FROM
                sys.tables t
                JOIN sys.indexes i ON i.object_id = t.object_id
                JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id
                JOIN sys.columns c ON ic.object_id = c.object_id and ic.column_id = c.column_id
            WHERE
                t.schema_id = SCHEMA_ID()
                AND i.name IS NOT NULL
                AND i.type > 0
                AND ic.is_included_column = 0
            ORDER BY
                t.name,
                i.name,
                ic.key_ordinal
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let Ok(table_name_ref) = row.get_ref(0) else {
            continue;
        };
        let table_name = table_name_ref.to_string();
        let Ok(index_name_ref) = row.get_ref(1) else {
            continue;
        };
        let index_name = index_name_ref.to_string();
        let Ok(column_name_ref) = row.get_ref(2) else {
            continue;
        };
        let column_name = column_name_ref.to_string();
        let Ok(ValueRef::Bool(unique)) = row.get_ref(3) else {
            continue;
        };
        let Some(table) = schema.get_mut(&table_name) else {
            continue;
        };

        if let Some(index) = table.get_index_mut(&index_name) {
            index.add_column(column_name);
        } else {
            let index = Index::new(index_name, vec![column_name], unique);
            table.add_index(index);
        }
    }

    Ok(())
}

async fn retrieve_primary_keys(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! {r"
            SELECT
                t.name AS table_name,
                kc.name AS constraint_name,
                c.name AS column_name
            FROM
                sys.key_constraints kc
                JOIN sys.tables t ON kc.parent_object_id = t.object_id
                JOIN sys.index_columns ic ON kc.parent_object_id = ic.object_id AND kc.unique_index_id = ic.index_id
                JOIN sys.columns c ON ic.object_id = c.object_id AND ic.column_id = c.column_id
            WHERE
                kc.type = 'PK'
                AND t.schema_id = SCHEMA_ID()
            ORDER BY
                t.name,
                kc.name,
                ic.key_ordinal
        "};
    let mut query_result = connection.query(sql, ()).await?;
    let mut pks: std::collections::BTreeMap<String, (String, Vec<String>)> =
        std::collections::BTreeMap::new();

    while let Some(row) = query_result.next().await? {
        let Ok(table_name_ref) = row.get_ref(0) else {
            continue;
        };
        let table_name = table_name_ref.to_string();
        let Ok(constraint_name_ref) = row.get_ref(1) else {
            continue;
        };
        let constraint_name = constraint_name_ref.to_string();
        let Ok(column_name_ref) = row.get_ref(2) else {
            continue;
        };
        let column_name = column_name_ref.to_string();

        let entry = pks
            .entry(table_name)
            .or_insert_with(|| (constraint_name.clone(), Vec::new()));
        if entry.0 == constraint_name {
            entry.1.push(column_name);
        }
    }
    drop(query_result);

    for (table_name, (constraint_name, columns)) in pks {
        if let Some(table) = schema.get_mut(&table_name) {
            table.set_primary_key(PrimaryKey::new(constraint_name, columns, false));
        }
    }

    Ok(())
}

type FkMap = std::collections::BTreeMap<(String, String), (String, Vec<String>, Vec<String>)>;

async fn retrieve_foreign_keys(connection: &mut dyn Connection, schema: &mut Schema) -> Result<()> {
    let sql = indoc! {r"
            SELECT
                tp.name AS table_name,
                fk.name AS constraint_name,
                cp.name AS column_name,
                tr.name AS referenced_table_name,
                cr.name AS referenced_column_name
            FROM
                sys.foreign_keys fk
                JOIN sys.tables tp ON fk.parent_object_id = tp.object_id
                JOIN sys.tables tr ON fk.referenced_object_id = tr.object_id
                JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id
                JOIN sys.columns cp ON fkc.parent_column_id = cp.column_id AND fkc.parent_object_id = cp.object_id
                JOIN sys.columns cr ON fkc.referenced_column_id = cr.column_id AND fkc.referenced_object_id = cr.object_id
            WHERE
                tp.schema_id = SCHEMA_ID()
            ORDER BY
                tp.name,
                fk.name,
                fkc.constraint_column_id
        "};
    let mut query_result = connection.query(sql, ()).await?;
    let mut fks: FkMap = std::collections::BTreeMap::new();

    while let Some(row) = query_result.next().await? {
        let Ok(table_name_ref) = row.get_ref(0) else {
            continue;
        };
        let table_name = table_name_ref.to_string();
        let Ok(constraint_name_ref) = row.get_ref(1) else {
            continue;
        };
        let constraint_name = constraint_name_ref.to_string();
        let Ok(column_name_ref) = row.get_ref(2) else {
            continue;
        };
        let column_name = column_name_ref.to_string();
        let Ok(referenced_table_ref) = row.get_ref(3) else {
            continue;
        };
        let referenced_table = referenced_table_ref.to_string();
        let Ok(referenced_column_ref) = row.get_ref(4) else {
            continue;
        };
        let referenced_column = referenced_column_ref.to_string();

        let entry = fks
            .entry((table_name, constraint_name))
            .or_insert_with(|| (referenced_table, Vec::new(), Vec::new()));
        entry.1.push(column_name);
        entry.2.push(referenced_column);
    }
    drop(query_result);

    for ((table_name, constraint_name), (referenced_table, columns, referenced_columns)) in fks {
        if let Some(table) = schema.get_mut(&table_name) {
            let fk = ForeignKey::new(
                constraint_name,
                columns,
                referenced_table,
                referenced_columns,
                false,
            );
            table.add_foreign_key(fk);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{MemoryQueryResult, MockConnection, Value};

    fn mem_result(cols: &[&str], rows: Vec<Vec<Value>>) -> MemoryQueryResult {
        MemoryQueryResult::new(cols.iter().map(|c| (*c).to_string()).collect(), rows)
    }

    fn mock_view_result() -> MemoryQueryResult {
        mem_result(
            &[
                "TABLE_NAME",
                "COLUMN_NAME",
                "DATA_TYPE",
                "CHARACTER_MAXIMUM_LENGTH",
                "IS_NULLABLE",
                "COLUMN_DEFAULT",
            ],
            vec![
                vec![],
                vec![Value::String("v_short".to_string())],
                vec![
                    Value::String("v_short".to_string()),
                    Value::String("c".to_string()),
                ],
                vec![
                    Value::String("v_short".to_string()),
                    Value::String("c".to_string()),
                    Value::String("int".to_string()),
                    Value::Null,
                ],
                vec![
                    Value::String("v_short".to_string()),
                    Value::String("c".to_string()),
                    Value::String("int".to_string()),
                    Value::Null,
                    Value::String("NO".to_string()),
                ],
                vec![
                    Value::String("active_users".to_string()),
                    Value::String("id".to_string()),
                    Value::String("int".to_string()),
                    Value::Null,
                    Value::String("NO".to_string()),
                    Value::Null,
                ],
                vec![
                    Value::String("active_users".to_string()),
                    Value::String("email".to_string()),
                    Value::String("nvarchar".to_string()),
                    Value::I32(100),
                    Value::String("YES".to_string()),
                    Value::String("''".to_string()),
                ],
            ],
        )
    }

    fn mock_table_result() -> MemoryQueryResult {
        mem_result(
            &[
                "table_name",
                "column_name",
                "data_type",
                "character_maximum_length",
                "is_nullable",
                "column_default",
            ],
            vec![
                vec![],
                vec![Value::String("t_short".to_string())],
                vec![
                    Value::String("t_short".to_string()),
                    Value::String("c".to_string()),
                ],
                vec![
                    Value::String("t_short".to_string()),
                    Value::String("c".to_string()),
                    Value::String("int".to_string()),
                    Value::Null,
                ],
                vec![
                    Value::String("t_short".to_string()),
                    Value::String("c".to_string()),
                    Value::String("int".to_string()),
                    Value::Null,
                    Value::String("NO".to_string()),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("id".to_string()),
                    Value::String("int".to_string()),
                    Value::Null,
                    Value::String("NO".to_string()),
                    Value::Null,
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("email".to_string()),
                    Value::String("nvarchar".to_string()),
                    Value::I32(255),
                    Value::String("YES".to_string()),
                    Value::String("none".to_string()),
                ],
            ],
        )
    }

    fn mock_index_result() -> MemoryQueryResult {
        mem_result(
            &["table_name", "index_name", "column_name", "is_unique"],
            vec![
                vec![],
                vec![Value::String("users".to_string())],
                vec![
                    Value::String("users".to_string()),
                    Value::String("ix".to_string()),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("ix".to_string()),
                    Value::String("id".to_string()),
                    Value::I32(1),
                ],
                vec![
                    Value::String("missing".to_string()),
                    Value::String("ix_missing".to_string()),
                    Value::String("id".to_string()),
                    Value::Bool(true),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("ix_users_email".to_string()),
                    Value::String("email".to_string()),
                    Value::Bool(true),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("ix_users_email".to_string()),
                    Value::String("id".to_string()),
                    Value::Bool(true),
                ],
            ],
        )
    }

    fn mock_pk_result() -> MemoryQueryResult {
        mem_result(
            &["table_name", "constraint_name", "column_name"],
            vec![
                vec![],
                vec![Value::String("users".to_string())],
                vec![
                    Value::String("users".to_string()),
                    Value::String("pk".to_string()),
                ],
                vec![
                    Value::String("missing".to_string()),
                    Value::String("pk_missing".to_string()),
                    Value::String("id".to_string()),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("PK_users".to_string()),
                    Value::String("id".to_string()),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("PK_users".to_string()),
                    Value::String("email".to_string()),
                ],
            ],
        )
    }

    fn mock_fk_result() -> MemoryQueryResult {
        mem_result(
            &[
                "table_name",
                "constraint_name",
                "column_name",
                "referenced_table_name",
                "referenced_column_name",
            ],
            vec![
                vec![],
                vec![Value::String("users".to_string())],
                vec![
                    Value::String("users".to_string()),
                    Value::String("fk".to_string()),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("fk".to_string()),
                    Value::String("id".to_string()),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("fk".to_string()),
                    Value::String("id".to_string()),
                    Value::String("orgs".to_string()),
                ],
                vec![
                    Value::String("missing".to_string()),
                    Value::String("FK_missing".to_string()),
                    Value::String("id".to_string()),
                    Value::String("orgs".to_string()),
                    Value::String("id".to_string()),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("FK_users_orgs".to_string()),
                    Value::String("id".to_string()),
                    Value::String("orgs".to_string()),
                    Value::String("id".to_string()),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("FK_users_orgs".to_string()),
                    Value::String("email".to_string()),
                    Value::String("orgs".to_string()),
                    Value::String("email".to_string()),
                ],
            ],
        )
    }

    #[tokio::test]
    async fn test_get_metadata_via_mock_connection() -> Result<()> {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let schema_queries = Arc::new(AtomicUsize::new(0));
        let schema_queries_clone = Arc::clone(&schema_queries);
        let mut mock = MockConnection::new();
        mock.expect_query().returning(move |sql, _params| {
            let result = if sql.contains("sys.databases") {
                mem_result(
                    &["name", "current_database"],
                    vec![
                        vec![],
                        vec![Value::String("master".to_string()), Value::Bool(true)],
                        vec![Value::String("tempdb".to_string()), Value::Bool(false)],
                    ],
                )
            } else if sql.contains("sys.schemas") {
                schema_queries_clone.fetch_add(1, Ordering::SeqCst);
                mem_result(
                    &["name", "current_schema"],
                    vec![
                        vec![],
                        vec![Value::String("dbo".to_string()), Value::Bool(true)],
                        vec![Value::String("guest".to_string()), Value::Bool(false)],
                    ],
                )
            } else if sql.contains("INFORMATION_SCHEMA.VIEWS") {
                assert!(sql.contains("c.TABLE_SCHEMA = SCHEMA_NAME()"));
                mock_view_result()
            } else if sql.contains("INFORMATION_SCHEMA.TABLES") {
                assert!(sql.contains("t.TABLE_TYPE = 'BASE TABLE'"));
                assert!(sql.contains("c.TABLE_SCHEMA = SCHEMA_NAME()"));
                mock_table_result()
            } else if sql.contains("sys.indexes") {
                assert!(sql.contains("t.schema_id = SCHEMA_ID()"));
                mock_index_result()
            } else if sql.contains("sys.key_constraints") {
                assert!(sql.contains("t.schema_id = SCHEMA_ID()"));
                mock_pk_result()
            } else {
                assert!(sql.contains("tp.schema_id = SCHEMA_ID()"));
                mock_fk_result()
            };
            Ok(Box::pin(result))
        });

        let metadata = get_metadata(&mut mock).await?;
        assert_eq!(metadata.catalogs().len(), 2);
        // Only the current catalog queries sys.schemas; non-current catalogs are not duplicated.
        assert_eq!(schema_queries.load(Ordering::SeqCst), 1);
        assert_eq!(metadata.get("tempdb").map(|c| c.schemas().len()), Some(0));
        let catalog = metadata.current_catalog();
        assert_eq!(catalog.map(Catalog::name), Some("master"));
        if let Some(catalog) = catalog {
            assert_eq!(catalog.schemas().len(), 2);
            let schema = catalog.current_schema();
            assert_eq!(schema.map(Schema::name), Some("dbo"));
            if let Some(schema) = schema {
                assert_eq!(schema.tables().len(), 1);
                assert_eq!(schema.views().len(), 1);
                if let Some(users) = schema.get("users") {
                    assert_eq!(users.columns().len(), 2);
                    assert_eq!(
                        users.get_column("email").map(Column::data_type),
                        Some("nvarchar(255)")
                    );
                    assert_eq!(
                        users.get_column("email").and_then(Column::default),
                        Some("none")
                    );
                    assert_eq!(
                        users.get_index("ix_users_email").map(Index::columns),
                        Some(&["email".to_string(), "id".to_string()][..])
                    );
                    assert_eq!(users.primary_key().map(PrimaryKey::name), Some("PK_users"));
                    let fk = users
                        .get_foreign_key("FK_users_orgs")
                        .expect("FK_users_orgs");
                    assert_eq!(fk.columns(), &["id".to_string(), "email".to_string()]);
                    assert_eq!(
                        fk.referenced_columns(),
                        &["id".to_string(), "email".to_string()]
                    );
                }
                if let Some(view) = schema.get_view("active_users") {
                    assert_eq!(view.columns().len(), 2);
                    assert_eq!(
                        view.get_column("email").map(Column::data_type),
                        Some("nvarchar(100)")
                    );
                }
            }
        }
        Ok(())
    }
}
