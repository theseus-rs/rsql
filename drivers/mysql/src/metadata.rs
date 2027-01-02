use indoc::indoc;
use rsql_driver::{
    Catalog, Column, Connection, ConnectionExt, ForeignKey, Index, Metadata, PrimaryKey,
    QueryResultExt, Result, Schema, Table, ValueRef, View,
};

const fn value_ref_is_true(value: &ValueRef<'_>) -> bool {
    match value {
        ValueRef::Bool(v) => *v,
        ValueRef::I8(v) => *v != 0,
        ValueRef::I16(v) => *v != 0,
        ValueRef::I32(v) => *v != 0,
        ValueRef::I64(v) => *v != 0,
        ValueRef::U8(v) => *v != 0,
        ValueRef::U16(v) => *v != 0,
        ValueRef::U32(v) => *v != 0,
        ValueRef::U64(v) => *v != 0,
        _ => false,
    }
}

pub(crate) async fn get_metadata(connection: &mut dyn Connection) -> Result<Metadata> {
    let mut metadata = Metadata::with_dialect(connection.dialect());

    retrieve_catalogs(connection, &mut metadata).await?;

    Ok(metadata)
}

async fn retrieve_catalogs(connection: &mut dyn Connection, metadata: &mut Metadata) -> Result<()> {
    let mut catalogs = Vec::new();
    let sql = indoc! { r"
        SELECT
            catalog_name,
            catalog_name = database() AS current_catalog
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
        let current = value_ref_is_true(&row.get_ref(1)?);
        catalogs.push(Catalog::new(catalog_name, current));
    }
    drop(query_result);

    // If there is only one catalog, set it as the current catalog
    if catalogs.len() == 1
        && let Some(catalog) = catalogs.first_mut()
    {
        catalog.set_current(true);
    }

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
            schema_name = schema() AS current_schema
        FROM
            information_schema.schemata
        GROUP BY
            schema_name
        ORDER BY
            schema_name
    "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let schema_name = row.get_ref(0)?.to_string();
        let current = value_ref_is_true(&row.get_ref(1)?);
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
                c.data_type,
                c.character_maximum_length,
                c.is_nullable,
                c.column_default
            FROM
                information_schema.columns c
                JOIN information_schema.views v
                    ON c.table_schema = v.table_schema
                    AND c.table_name = v.table_name
            WHERE
                c.table_schema = schema()
            ORDER BY
                c.table_name,
                c.ordinal_position
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let view_name_ref = row.get_ref(0)?;
        let column_name = row.get_ref(1)?.to_string();
        let data_type_ref = row.get_ref(2)?;
        let max_len = row.get_ref(3)?;
        let column_type = if max_len.is_null() {
            data_type_ref.to_string()
        } else {
            format!("{data_type_ref}({max_len})")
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
                c.table_name,
                c.column_name,
                c.data_type,
                c.character_maximum_length,
                c.is_nullable,
                c.column_default
            FROM
                information_schema.columns c
                JOIN information_schema.tables t
                    ON c.table_schema = t.table_schema
                    AND c.table_name = t.table_name
            WHERE
                t.table_type = 'BASE TABLE'
                AND c.table_schema = schema()
            ORDER BY
                c.table_name,
                c.ordinal_position
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let table_name_ref = row.get_ref(0)?;
        let column_name = row.get_ref(1)?.to_string();
        let data_type_ref = row.get_ref(2)?;
        let max_len = row.get_ref(3)?;
        let column_type = if max_len.is_null() {
            data_type_ref.to_string()
        } else {
            format!("{data_type_ref}({max_len})")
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
            SELECT DISTINCT
                table_name,
                index_name,
                column_name,
                non_unique,
                seq_in_index
            FROM
                information_schema.statistics
            WHERE
                table_schema = database()
            ORDER BY
                table_name,
                index_name,
                seq_in_index
        "};
    let mut query_result = connection.query(sql, ()).await?;

    while let Some(row) = query_result.next().await? {
        let table_name_ref = row.get_ref(0)?;
        let index_name_ref = row.get_ref(1)?;
        let column_name_ref = row.get_ref(2)?;
        if column_name_ref.is_null() {
            continue;
        }
        let column_name = column_name_ref.to_string();
        let non_unique = row.get_ref(3)?;
        let unique = non_unique
            .as_i64()
            .map_or_else(|| non_unique.to_string() == "0", |v| v == 0);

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
                kcu.TABLE_NAME,
                kcu.CONSTRAINT_NAME,
                kcu.COLUMN_NAME
            FROM
                information_schema.KEY_COLUMN_USAGE kcu
            WHERE
                kcu.TABLE_SCHEMA = database()
                AND kcu.CONSTRAINT_NAME = 'PRIMARY'
            ORDER BY
                kcu.TABLE_NAME,
                kcu.ORDINAL_POSITION
        "};
    let mut query_result = connection.query(sql, ()).await?;
    let mut pks: std::collections::BTreeMap<String, (String, Vec<String>)> =
        std::collections::BTreeMap::new();

    while let Some(row) = query_result.next().await? {
        let table_name = row.get_ref(0)?.to_string();
        let constraint_name = row.get_ref(1)?.to_string();
        let column_name = row.get_ref(2)?.to_string();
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
                kcu.TABLE_NAME,
                kcu.CONSTRAINT_NAME,
                kcu.COLUMN_NAME,
                kcu.REFERENCED_TABLE_NAME,
                kcu.REFERENCED_COLUMN_NAME
            FROM
                information_schema.KEY_COLUMN_USAGE kcu
            WHERE
                kcu.TABLE_SCHEMA = database()
                AND kcu.REFERENCED_TABLE_NAME IS NOT NULL
            ORDER BY
                kcu.TABLE_NAME,
                kcu.CONSTRAINT_NAME,
                kcu.ORDINAL_POSITION
        "};
    let mut query_result = connection.query(sql, ()).await?;
    let mut fks: FkMap = std::collections::BTreeMap::new();

    while let Some(row) = query_result.next().await? {
        let table_name = row.get_ref(0)?.to_string();
        let constraint_name = row.get_ref(1)?.to_string();
        let column_name = row.get_ref(2)?.to_string();
        let referenced_table = row.get_ref(3)?.to_string();
        let referenced_column = row.get_ref(4)?.to_string();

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

    #[test]
    fn test_value_ref_is_true_all_variants() {
        assert!(value_ref_is_true(&ValueRef::Bool(true)));
        assert!(!value_ref_is_true(&ValueRef::Bool(false)));
        assert!(value_ref_is_true(&ValueRef::I8(1)));
        assert!(!value_ref_is_true(&ValueRef::I8(0)));
        assert!(value_ref_is_true(&ValueRef::I16(-1)));
        assert!(!value_ref_is_true(&ValueRef::I16(0)));
        assert!(value_ref_is_true(&ValueRef::I32(1)));
        assert!(!value_ref_is_true(&ValueRef::I32(0)));
        assert!(value_ref_is_true(&ValueRef::I64(2)));
        assert!(!value_ref_is_true(&ValueRef::I64(0)));
        assert!(value_ref_is_true(&ValueRef::U8(1)));
        assert!(!value_ref_is_true(&ValueRef::U8(0)));
        assert!(value_ref_is_true(&ValueRef::U16(1)));
        assert!(!value_ref_is_true(&ValueRef::U16(0)));
        assert!(value_ref_is_true(&ValueRef::U32(1)));
        assert!(!value_ref_is_true(&ValueRef::U32(0)));
        assert!(value_ref_is_true(&ValueRef::U64(1)));
        assert!(!value_ref_is_true(&ValueRef::U64(0)));
        assert!(!value_ref_is_true(&ValueRef::Null));
        assert!(!value_ref_is_true(&ValueRef::Str("1")));
        assert!(!value_ref_is_true(&ValueRef::F64(1.0)));
    }

    fn mem_result(cols: &[&str], rows: Vec<Vec<Value>>) -> MemoryQueryResult {
        MemoryQueryResult::new(cols.iter().map(|c| (*c).to_string()).collect(), rows)
    }

    fn mock_view_result() -> MemoryQueryResult {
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
                    Value::String("varchar".to_string()),
                    Value::I64(100),
                    Value::String("YES".to_string()),
                    Value::String("none".to_string()),
                ],
                vec![
                    Value::I32(101),
                    Value::String("col_a".to_string()),
                    Value::String("int".to_string()),
                    Value::Null,
                    Value::String("NO".to_string()),
                    Value::Null,
                ],
                vec![
                    Value::I32(101),
                    Value::String("col_b".to_string()),
                    Value::String("text".to_string()),
                    Value::Null,
                    Value::String("YES".to_string()),
                    Value::Null,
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
                    Value::String("varchar".to_string()),
                    Value::I64(255),
                    Value::String("YES".to_string()),
                    Value::String("guest@example.com".to_string()),
                ],
                vec![
                    Value::I32(42),
                    Value::String("k".to_string()),
                    Value::String("int".to_string()),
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

    fn mock_index_result() -> MemoryQueryResult {
        mem_result(
            &[
                "table_name",
                "index_name",
                "column_name",
                "non_unique",
                "seq_in_index",
            ],
            vec![
                vec![
                    Value::String("users".to_string()),
                    Value::String("idx_users_email".to_string()),
                    Value::String("email".to_string()),
                    Value::I64(0),
                    Value::I64(1),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("idx_users_email".to_string()),
                    Value::String("id".to_string()),
                    Value::I64(0),
                    Value::I64(2),
                ],
                vec![
                    Value::String("missing_table".to_string()),
                    Value::String("idx_missing".to_string()),
                    Value::String("x".to_string()),
                    Value::I64(1),
                    Value::I64(1),
                ],
                vec![
                    Value::I32(42),
                    Value::I32(7),
                    Value::String("k".to_string()),
                    Value::String("0".to_string()),
                    Value::I64(1),
                ],
                vec![
                    Value::I32(42),
                    Value::I32(7),
                    Value::String("v".to_string()),
                    Value::String("0".to_string()),
                    Value::I64(2),
                ],
            ],
        )
    }

    fn mock_pk_result() -> MemoryQueryResult {
        mem_result(
            &["TABLE_NAME", "CONSTRAINT_NAME", "COLUMN_NAME"],
            vec![
                vec![
                    Value::String("users".to_string()),
                    Value::String("PRIMARY".to_string()),
                    Value::String("id".to_string()),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("PRIMARY".to_string()),
                    Value::String("email".to_string()),
                ],
                vec![
                    Value::String("missing_table".to_string()),
                    Value::String("PRIMARY".to_string()),
                    Value::String("id".to_string()),
                ],
                vec![
                    Value::I32(42),
                    Value::String("PRIMARY".to_string()),
                    Value::String("k".to_string()),
                ],
            ],
        )
    }

    fn mock_fk_result() -> MemoryQueryResult {
        mem_result(
            &[
                "TABLE_NAME",
                "CONSTRAINT_NAME",
                "COLUMN_NAME",
                "REFERENCED_TABLE_NAME",
                "REFERENCED_COLUMN_NAME",
            ],
            vec![
                vec![
                    Value::String("users".to_string()),
                    Value::String("fk_users_org".to_string()),
                    Value::String("id".to_string()),
                    Value::String("orgs".to_string()),
                    Value::String("id".to_string()),
                ],
                vec![
                    Value::String("users".to_string()),
                    Value::String("fk_users_org".to_string()),
                    Value::String("email".to_string()),
                    Value::String("orgs".to_string()),
                    Value::String("email".to_string()),
                ],
                vec![
                    Value::String("missing_table".to_string()),
                    Value::String("fk_missing".to_string()),
                    Value::String("id".to_string()),
                    Value::String("orgs".to_string()),
                    Value::String("id".to_string()),
                ],
                vec![
                    Value::I32(42),
                    Value::I32(99),
                    Value::String("k".to_string()),
                    Value::String("users".to_string()),
                    Value::String("id".to_string()),
                ],
                vec![
                    Value::I32(42),
                    Value::I32(99),
                    Value::String("v".to_string()),
                    Value::String("users".to_string()),
                    Value::String("email".to_string()),
                ],
            ],
        )
    }

    fn build_mock_connection(single_catalog: bool) -> MockConnection {
        let mut mock = MockConnection::new();
        mock.expect_query().returning(move |sql, _params| {
            let result = if sql.contains("catalog_name") {
                if single_catalog {
                    mem_result(
                        &["catalog_name", "current_catalog"],
                        vec![vec![Value::String("def".to_string()), Value::I64(0)]],
                    )
                } else {
                    mem_result(
                        &["catalog_name", "current_catalog"],
                        vec![
                            vec![Value::String("def".to_string()), Value::I64(1)],
                            vec![Value::String("other".to_string()), Value::I64(0)],
                        ],
                    )
                }
            } else if sql.contains("schema_name") {
                mem_result(
                    &["schema_name", "current_schema"],
                    vec![
                        vec![Value::String("app".to_string()), Value::Bool(true)],
                        vec![Value::String("archive".to_string()), Value::Bool(false)],
                    ],
                )
            } else if sql.contains("JOIN information_schema.views") {
                mock_view_result()
            } else if sql.contains("information_schema.columns") {
                mock_table_result()
            } else if sql.contains("information_schema.statistics") {
                mock_index_result()
            } else if sql.contains("CONSTRAINT_NAME = 'PRIMARY'") {
                mock_pk_result()
            } else {
                mock_fk_result()
            };
            Ok(Box::pin(result))
        });
        mock
    }

    #[tokio::test]
    async fn test_get_metadata_single_catalog_and_all_objects() -> Result<()> {
        let mut mock = build_mock_connection(true);
        let metadata = get_metadata(&mut mock).await?;

        assert_eq!(metadata.catalogs().len(), 1);
        let catalog = metadata.current_catalog();
        assert!(catalog.is_some());
        if let Some(catalog) = catalog {
            assert_eq!(catalog.name(), "def");
            assert_eq!(catalog.schemas().len(), 2);
            let schema = catalog.current_schema();
            assert!(schema.is_some());
            if let Some(schema) = schema {
                assert_eq!(schema.name(), "app");
                assert_eq!(schema.tables().len(), 2);
                assert_eq!(schema.views().len(), 2);

                let users = schema.get("users");
                assert!(users.is_some());
                if let Some(users) = users {
                    assert_eq!(users.columns().len(), 2);
                    assert_eq!(
                        users.get_column("email").map(Column::data_type),
                        Some("varchar(255)")
                    );
                    assert_eq!(
                        users.get_column("email").and_then(Column::default),
                        Some("guest@example.com")
                    );
                    assert_eq!(
                        users.get_index("idx_users_email").map(Index::columns),
                        Some(&["email".to_string(), "id".to_string()][..])
                    );
                    assert_eq!(
                        users.primary_key().map(PrimaryKey::columns),
                        Some(&["id".to_string(), "email".to_string()][..])
                    );
                    let fk = users.get_foreign_key("fk_users_org").expect("fk_users_org");
                    assert_eq!(fk.columns(), &["id".to_string(), "email".to_string()]);
                    assert_eq!(
                        fk.referenced_columns(),
                        &["id".to_string(), "email".to_string()]
                    );
                }

                let num_table = schema.get("42");
                assert!(num_table.is_some());
                if let Some(num_table) = num_table {
                    assert_eq!(num_table.columns().len(), 2);
                    assert!(num_table.get_index("7").is_some());
                    assert!(num_table.primary_key().is_some());
                    assert!(num_table.get_foreign_key("99").is_some());
                }

                let active_users = schema.get_view("active_users");
                assert!(active_users.is_some());
                if let Some(view) = active_users {
                    assert_eq!(view.columns().len(), 2);
                    assert_eq!(
                        view.get_column("email").map(Column::data_type),
                        Some("varchar(100)")
                    );
                }
                assert!(schema.get_view("101").is_some());
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_get_metadata_multiple_catalogs() -> Result<()> {
        let mut mock = build_mock_connection(false);
        let metadata = get_metadata(&mut mock).await?;
        assert_eq!(metadata.catalogs().len(), 2);
        assert_eq!(metadata.current_catalog().map(Catalog::name), Some("def"));
        Ok(())
    }
}
