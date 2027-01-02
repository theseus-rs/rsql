use crate::Connection;
use crate::connection::{invoke_cached, java_string, jdbc_error};
use crate::results::JdbcQueryResult;
use ristretto_vm::Value as JavaValue;
use rsql_driver::{
    Catalog, Column, ForeignKey, Index, Metadata, PrimaryKey, QueryResult, QueryResultExt, Result,
    Row, Schema, Table, ValueRef, View,
};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

enum TableKind {
    Table,
    View,
}

fn table_kind(kind: &str) -> Option<TableKind> {
    let kind = kind.to_ascii_uppercase();
    if kind.contains("SYSTEM") || kind.contains("INDEX") || kind.contains("SEQUENCE") {
        return None;
    }
    if kind.contains("VIEW") {
        Some(TableKind::View)
    } else if kind.contains("TABLE") || kind.contains("TEMPORARY") {
        Some(TableKind::Table)
    } else {
        None
    }
}

fn escape_pattern(name: &str, escape: &str) -> String {
    if escape.is_empty() {
        return name.to_owned();
    }
    name.replace(escape, &format!("{escape}{escape}"))
        .replace('%', &format!("{escape}%"))
        .replace('_', &format!("{escape}_"))
}

async fn open_metadata_result<'c>(
    connection: &'c Connection,
    metadata: &JavaValue,
    method: &'static str,
    arguments: &[JavaValue],
) -> Result<JdbcQueryResult<'c>> {
    let result_set = invoke_cached(
        &connection.vm,
        &connection.method_cache,
        metadata,
        method,
        arguments,
    )
    .await?;
    JdbcQueryResult::open(
        Arc::clone(&connection.vm),
        connection.method_cache.clone(),
        result_set.clone(),
        result_set,
        Some(Arc::clone(&connection.pending_close)),
        false,
    )
    .await
}

fn row_table_kind(row: &dyn Row, index: Option<usize>) -> Result<Option<TableKind>> {
    let Some(index) = index else {
        return Ok(None);
    };
    Ok(match row.get_ref(index)? {
        ValueRef::Str(text) => table_kind(text),
        ValueRef::Null => None,
        other => table_kind(&other.to_string()),
    })
}

fn row_is_unique(row: &(impl Row + ?Sized), index: Option<usize>) -> Result<bool> {
    let Some(index) = index else {
        return Ok(false);
    };
    Ok(matches!(
        row.get_ref(index)?,
        ValueRef::Bool(false)
            | ValueRef::I8(0)
            | ValueRef::I16(0)
            | ValueRef::I32(0)
            | ValueRef::I64(0)
    ))
}

fn row_string(row: &dyn Row, index: Option<usize>) -> Result<String> {
    let Some(index) = index else {
        return Ok(String::new());
    };
    let value = row.get_ref(index)?;
    if value.is_null() {
        Ok(String::new())
    } else if let ValueRef::Str(text) = value {
        Ok(text.to_string())
    } else {
        Ok(value.to_string())
    }
}

fn row_optional(row: &(impl Row + ?Sized), index: Option<usize>) -> Result<Option<String>> {
    let Some(index) = index else {
        return Ok(None);
    };
    let value = row.get_ref(index)?;
    if value.is_null() {
        Ok(None)
    } else if let ValueRef::Str(text) = value {
        Ok(Some(text.to_string()))
    } else {
        Ok(Some(value.to_string()))
    }
}

fn row_ordinal(row: &(impl Row + ?Sized), index: Option<usize>) -> Result<i32> {
    let Some(index) = index else {
        return Ok(0);
    };
    let value = row.get_ref(index)?;
    if value.is_null() {
        return Ok(0);
    }
    if let Some(number) = value.as_i64() {
        return Ok(i32::try_from(number).unwrap_or_default());
    }
    if let ValueRef::Str(text) = value {
        return Ok(text.parse().unwrap_or_default());
    }
    Ok(value.to_string().parse().unwrap_or_default())
}

fn row_is_not_null_flag(row: &dyn Row, index: Option<usize>) -> Result<bool> {
    let Some(index) = index else {
        return Ok(false);
    };
    Ok(matches!(row.get_ref(index)?, ValueRef::Str("NO")))
}

pub(crate) async fn metadata(connection: &Connection) -> Result<Metadata> {
    let vm = &connection.vm;
    let cache = &connection.method_cache;
    let jdbc = invoke_cached(
        vm,
        cache,
        &connection.inner,
        "getMetaData()Ljava/sql/DatabaseMetaData;",
        &[],
    )
    .await?;
    let current_catalog = invoke_cached(
        vm,
        cache,
        &connection.inner,
        "getCatalog()Ljava/lang/String;",
        &[],
    )
    .await?;
    let current_schema = invoke_cached(
        vm,
        cache,
        &connection.inner,
        "getSchema()Ljava/lang/String;",
        &[],
    )
    .await
    .unwrap_or(JavaValue::Object(None));
    let catalog_name = if current_catalog.is_null() {
        String::new()
    } else {
        current_catalog.as_string().map_err(jdbc_error)?
    };
    let schema_name = if current_schema.is_null() {
        String::new()
    } else {
        current_schema.as_string().map_err(jdbc_error)?
    };
    let mut metadata = Metadata::new();

    {
        let mut catalogs =
            open_metadata_result(connection, &jdbc, "getCatalogs()Ljava/sql/ResultSet;", &[])
                .await?;
        let cat_col = catalogs.schema().index_of_ignore_ascii_case("TABLE_CAT");
        while let Some(row) = catalogs.next().await? {
            let name = row_string(row, cat_col)?;
            let is_current = name == catalog_name;
            metadata.add(Catalog::new(name, is_current));
        }
    }

    {
        let mut schemas =
            open_metadata_result(connection, &jdbc, "getSchemas()Ljava/sql/ResultSet;", &[])
                .await?;
        let schem_col = schemas.schema().index_of_ignore_ascii_case("TABLE_SCHEM");
        let cat_col = schemas.schema().index_of_ignore_ascii_case("TABLE_CATALOG");
        while let Some(row) = schemas.next().await? {
            let name = row_string(row, schem_col)?;
            let catalog = row_optional(row, cat_col)?.unwrap_or_else(|| catalog_name.clone());
            let is_current = catalog == catalog_name;
            let catalog = metadata.get_or_insert_catalog(catalog, is_current);
            let is_current = name == schema_name;
            catalog.add(Schema::new(name, is_current));
        }
    }

    let catalog = metadata.get_or_insert_catalog(catalog_name, true);
    let schema = catalog.get_or_insert_schema(schema_name, true);
    tables(connection, &jdbc, &current_catalog, &current_schema, schema).await?;
    Ok(metadata)
}

async fn tables(
    connection: &Connection,
    jdbc: &JavaValue,
    current_catalog: &JavaValue,
    current_schema: &JavaValue,
    schema: &mut Schema,
) -> Result<()> {
    let vm = &connection.vm;
    let cache = &connection.method_cache;
    let raw_escape = invoke_cached(
        vm,
        cache,
        jdbc,
        "getSearchStringEscape()Ljava/lang/String;",
        &[],
    )
    .await?;
    let escape = if raw_escape.is_null() {
        String::new()
    } else {
        raw_escape.as_string().map_err(jdbc_error)?
    };
    let schema_pattern = if current_schema.is_null() {
        current_schema.clone()
    } else {
        java_string(
            vm,
            &escape_pattern(&current_schema.as_string().map_err(jdbc_error)?, &escape),
        )
        .await?
    };
    let wildcard = java_string(vm, "%").await?;
    let mut table_entries = Vec::new();
    {
        let mut table_rows = open_metadata_result(
            connection,
            jdbc,
            "getTables(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;[Ljava/lang/String;)Ljava/sql/ResultSet;",
            &[
                current_catalog.clone(),
                schema_pattern.clone(),
                wildcard,
                JavaValue::Object(None),
            ],
        )
        .await?;
        let type_col = table_rows.schema().index_of_ignore_ascii_case("TABLE_TYPE");
        let name_col = table_rows.schema().index_of_ignore_ascii_case("TABLE_NAME");
        while let Some(row) = table_rows.next().await? {
            let kind = row_table_kind(row, type_col)?;
            let Some(kind) = kind else {
                continue;
            };
            table_entries.push((kind, row_string(row, name_col)?));
        }
    }

    for (kind, name) in table_entries {
        let arguments = [
            current_catalog.clone(),
            current_schema.clone(),
            java_string(vm, &name).await?,
        ];
        let column_arguments = [
            current_catalog.clone(),
            schema_pattern.clone(),
            java_string(vm, &escape_pattern(&name, &escape)).await?,
            JavaValue::Object(None),
        ];
        let columns = read_columns(connection, jdbc, &column_arguments).await?;
        match kind {
            TableKind::View => {
                let mut view = View::new(name);
                for column in columns {
                    view.add_column(column);
                }
                schema.add_view(view);
            }
            TableKind::Table => {
                let mut table = Table::new(name);
                for column in columns {
                    table.add_column(column);
                }
                keys(connection, jdbc, &arguments, &mut table).await?;
                schema.add(table);
            }
        }
    }
    Ok(())
}

async fn read_columns(
    connection: &Connection,
    jdbc: &JavaValue,
    column_arguments: &[JavaValue],
) -> Result<Vec<Column>> {
    let mut rows = open_metadata_result(
        connection,
        jdbc,
        "getColumns(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/sql/ResultSet;",
        column_arguments,
    )
    .await?;
    let ord_col = rows.schema().index_of_ignore_ascii_case("ORDINAL_POSITION");
    let name_col = rows.schema().index_of_ignore_ascii_case("COLUMN_NAME");
    let type_col = rows.schema().index_of_ignore_ascii_case("TYPE_NAME");
    let nullable_col = rows.schema().index_of_ignore_ascii_case("IS_NULLABLE");
    let default_col = rows.schema().index_of_ignore_ascii_case("COLUMN_DEF");

    let mut columns = Vec::new();
    while let Some(row) = rows.next().await? {
        let ordinal = row_ordinal(row, ord_col)?;
        let column = Column::new(
            row_string(row, name_col)?,
            row_string(row, type_col)?,
            row_is_not_null_flag(row, nullable_col)?,
            row_optional(row, default_col)?,
        );
        columns.push((ordinal, column));
    }
    columns.sort_by_key(|(ordinal, _)| *ordinal);
    Ok(columns.into_iter().map(|(_, column)| column).collect())
}

async fn keys(
    connection: &Connection,
    jdbc: &JavaValue,
    arguments: &[JavaValue],
    table: &mut Table,
) -> Result<()> {
    read_primary_key(connection, jdbc, arguments, table).await?;
    read_indexes(connection, jdbc, arguments, table).await?;
    read_foreign_keys(connection, jdbc, arguments, table).await?;
    Ok(())
}

async fn read_primary_key(
    connection: &Connection,
    jdbc: &JavaValue,
    arguments: &[JavaValue],
    table: &mut Table,
) -> Result<()> {
    let mut rows = open_metadata_result(
        connection,
        jdbc,
        "getPrimaryKeys(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/sql/ResultSet;",
        arguments,
    )
    .await?;
    let seq_col = rows.schema().index_of_ignore_ascii_case("KEY_SEQ");
    let pk_name_col = rows.schema().index_of_ignore_ascii_case("PK_NAME");
    let col_name_col = rows.schema().index_of_ignore_ascii_case("COLUMN_NAME");

    let mut primary = Vec::new();
    while let Some(row) = rows.next().await? {
        primary.push((
            row_ordinal(row, seq_col)?,
            row_string(row, pk_name_col)?,
            row_string(row, col_name_col)?,
        ));
    }
    primary.sort_by_key(|(seq, _, _)| *seq);
    if let Some((_, pk_name, _)) = primary.first() {
        let pk_name = pk_name.clone();
        let columns = primary.into_iter().map(|(_, _, col)| col).collect();
        table.set_primary_key(PrimaryKey::new(pk_name, columns, false));
    }
    Ok(())
}

async fn read_indexes(
    connection: &Connection,
    jdbc: &JavaValue,
    arguments: &[JavaValue],
    table: &mut Table,
) -> Result<()> {
    let mut index_arguments = Vec::with_capacity(arguments.len() + 2);
    index_arguments.extend_from_slice(arguments);
    index_arguments.push(JavaValue::from(false));
    index_arguments.push(JavaValue::from(true));

    let mut rows = open_metadata_result(
        connection,
        jdbc,
        "getIndexInfo(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;ZZ)Ljava/sql/ResultSet;",
        &index_arguments,
    )
    .await?;
    collect_indexes(&mut rows, table).await
}

async fn collect_indexes(rows: &mut impl QueryResultExt, table: &mut Table) -> Result<()> {
    let index_name_col = rows.schema().index_of_ignore_ascii_case("INDEX_NAME");
    let ord_col = rows.schema().index_of_ignore_ascii_case("ORDINAL_POSITION");
    let non_unique_col = rows.schema().index_of_ignore_ascii_case("NON_UNIQUE");
    let col_name_col = rows.schema().index_of_ignore_ascii_case("COLUMN_NAME");

    let mut groups: BTreeMap<String, Vec<(i32, bool, Option<String>)>> = BTreeMap::new();
    while let Some(row) = rows.next().await? {
        if let Some(name) = row_optional(row, index_name_col)? {
            groups.entry(name).or_default().push((
                row_ordinal(row, ord_col)?,
                row_is_unique(row, non_unique_col)?,
                row_optional(row, col_name_col)?,
            ));
        }
    }
    for (name, mut entries) in groups {
        entries.sort_by_key(|(ordinal, _, _)| *ordinal);
        let unique = entries.first().is_some_and(|(_, unique, _)| *unique);
        let columns = entries.into_iter().filter_map(|(_, _, col)| col).collect();
        table.add_index(Index::new(name, columns, unique));
    }
    Ok(())
}

fn build_fk_parts(
    mut entries: Vec<(i32, String, String, String)>,
) -> (Vec<String>, String, Vec<String>) {
    entries.sort_by_key(|(seq, _, _, _)| *seq);
    let referenced_table = entries
        .first()
        .map_or_default(|(_, _, pk_table, _)| pk_table.clone());
    let mut local_cols = Vec::with_capacity(entries.len());
    let mut ref_cols = Vec::with_capacity(entries.len());
    for (_, fk_col_name, _, pk_col_name) in entries {
        local_cols.push(fk_col_name);
        ref_cols.push(pk_col_name);
    }
    (local_cols, referenced_table, ref_cols)
}

fn group_foreign_keys(
    table_name: &str,
    rows: Vec<(String, i32, String, String, String)>,
) -> Vec<ForeignKey> {
    let mut named_groups: BTreeMap<String, Vec<(i32, String, String, String)>> = BTreeMap::new();
    let mut unnamed_groups: Vec<Vec<(i32, String, String, String)>> = Vec::new();

    for (name, seq, fk_col_name, pk_table, pk_col_name) in rows {
        if name.is_empty() {
            let start_new = unnamed_groups.last().is_none_or(|group| {
                seq <= 1 || group.first().is_some_and(|(_, _, tbl, _)| tbl != &pk_table)
            });
            if start_new {
                unnamed_groups.push(Vec::new());
            }
            if let Some(group) = unnamed_groups.last_mut() {
                group.push((seq, fk_col_name, pk_table, pk_col_name));
            }
        } else {
            named_groups
                .entry(name)
                .or_default()
                .push((seq, fk_col_name, pk_table, pk_col_name));
        }
    }

    let mut result = Vec::with_capacity(named_groups.len() + unnamed_groups.len());
    let mut used_names: HashSet<String> = named_groups.keys().cloned().collect();

    for (name, entries) in named_groups {
        if !entries.is_empty() {
            let (local_cols, referenced_table, ref_cols) = build_fk_parts(entries);
            result.push(ForeignKey::new(
                name,
                local_cols,
                referenced_table,
                ref_cols,
                false,
            ));
        }
    }
    for (idx, entries) in unnamed_groups.into_iter().enumerate() {
        if !entries.is_empty() {
            let (local_cols, referenced_table, ref_cols) = build_fk_parts(entries);
            let mut suffix = idx;
            let name = loop {
                let candidate = format!("{table_name}_{}_fk_{suffix}", local_cols.join("_"));
                if used_names.insert(candidate.clone()) {
                    break candidate;
                }
                suffix += 1;
            };
            result.push(ForeignKey::new(
                name,
                local_cols,
                referenced_table,
                ref_cols,
                false,
            ));
        }
    }
    result
}

async fn read_foreign_keys(
    connection: &Connection,
    jdbc: &JavaValue,
    arguments: &[JavaValue],
    table: &mut Table,
) -> Result<()> {
    let mut rows = open_metadata_result(
        connection,
        jdbc,
        "getImportedKeys(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)Ljava/sql/ResultSet;",
        arguments,
    )
    .await?;
    let fk_name_col = rows.schema().index_of_ignore_ascii_case("FK_NAME");
    let seq_col = rows.schema().index_of_ignore_ascii_case("KEY_SEQ");
    let fk_col = rows.schema().index_of_ignore_ascii_case("FKCOLUMN_NAME");
    let pk_table_col = rows.schema().index_of_ignore_ascii_case("PKTABLE_NAME");
    let pk_col = rows.schema().index_of_ignore_ascii_case("PKCOLUMN_NAME");

    let mut raw_rows = Vec::new();
    while let Some(row) = rows.next().await? {
        raw_rows.push((
            row_string(row, fk_name_col)?,
            row_ordinal(row, seq_col)?,
            row_string(row, fk_col)?,
            row_string(row, pk_table_col)?,
            row_string(row, pk_col)?,
        ));
    }
    for fk in group_foreign_keys(table.name(), raw_rows) {
        table.add_foreign_key(fk);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{OwnedRow, ResultSchema, Value};

    #[test]
    fn table_kind_classification() {
        for kind in [
            "TABLE",
            "BASE TABLE",
            "FOREIGN TABLE",
            "PARTITIONED TABLE",
            "VIRTUAL TABLE",
            "TEMPORARY TABLE",
            "GLOBAL TEMPORARY",
            "LOCAL TEMPORARY",
            "table",
        ] {
            assert!(matches!(table_kind(kind), Some(TableKind::Table)), "{kind}");
        }
        for kind in ["VIEW", "MATERIALIZED VIEW", "TEMPORARY VIEW", "view"] {
            assert!(matches!(table_kind(kind), Some(TableKind::View)), "{kind}");
        }
        for kind in [
            "SYSTEM TABLE",
            "SYSTEM VIEW",
            "SYSTEM INDEX",
            "SYSTEM TOAST TABLE",
            "INDEX",
            "PARTITIONED INDEX",
            "SEQUENCE",
            "TEMPORARY SEQUENCE",
            "TYPE",
            "",
        ] {
            assert!(table_kind(kind).is_none(), "{kind}");
        }
    }

    #[test]
    fn escape_pattern_handles_empty_and_special_characters() {
        assert_eq!(escape_pattern("a_b%c", ""), "a_b%c");
        assert_eq!(escape_pattern(r"a_b%c\d", r"\"), r"a\_b\%c\\d");
    }

    #[test]
    fn is_unique_supports_booleans_and_integers() -> Result<()> {
        let schema = ResultSchema::from_names(["NON_UNIQUE"]);
        for value in [
            Value::Bool(false),
            Value::I8(0),
            Value::I16(0),
            Value::I32(0),
            Value::I64(0),
        ] {
            let row = OwnedRow::new(Arc::clone(&schema), vec![value]);
            assert!(row_is_unique(&row, Some(0))?);
        }
        for value in [Value::Bool(true), Value::I32(1), Value::Null] {
            let row = OwnedRow::new(Arc::clone(&schema), vec![value]);
            assert!(!row_is_unique(&row, Some(0))?);
        }
        let empty_row = OwnedRow::new(ResultSchema::empty(), Vec::new());
        assert!(!row_is_unique(&empty_row, None)?);
        Ok(())
    }

    #[test]
    fn row_helpers() -> Result<()> {
        let schema = ResultSchema::from_names(["str", "null", "ord", "bad_ord", "nullable"]);
        let row = OwnedRow::new(
            schema,
            vec![
                Value::String("abc".into()),
                Value::Null,
                Value::I32(3),
                Value::String("nan".into()),
                Value::String("NO".into()),
            ],
        );
        assert_eq!(row_string(&row, Some(2))?, "3");
        assert_eq!(row_optional(&row, Some(2))?.as_deref(), Some("3"));
        assert_eq!(row_ordinal(&row, Some(1))?, 0);
        assert!(row_table_kind(&row, None)?.is_none());
        assert!(row_table_kind(&row, Some(1))?.is_none());
        assert!(row_table_kind(&row, Some(2))?.is_none());
        let decimal = OwnedRow::new(
            ResultSchema::from_names(["ord"]),
            vec![Value::Decimal(7.into())],
        );
        assert_eq!(row_ordinal(&decimal, Some(0))?, 7);
        assert_eq!(row_string(&row, Some(0))?, "abc");
        assert_eq!(row_string(&row, Some(1))?, "");
        assert_eq!(row_string(&row, None)?, "");
        assert_eq!(row_optional(&row, Some(0))?.as_deref(), Some("abc"));
        assert_eq!(row_optional(&row, Some(1))?, None);
        assert_eq!(row_optional(&row, None)?, None);
        assert_eq!(row_ordinal(&row, Some(2))?, 3);
        assert_eq!(row_ordinal(&row, Some(3))?, 0);
        assert_eq!(row_ordinal(&row, None)?, 0);
        assert!(row_is_not_null_flag(&row, Some(4))?);
        assert!(!row_is_not_null_flag(&row, Some(0))?);
        assert!(!row_is_not_null_flag(&row, None)?);
        Ok(())
    }

    #[tokio::test]
    async fn index_metadata_ignores_table_statistics() -> Result<()> {
        use rsql_driver::MemoryQueryResult;
        let mut rows = MemoryQueryResult::new(
            vec!["INDEX_NAME".to_string(), "COLUMN_NAME".to_string()],
            vec![
                vec![Value::Null, Value::Null],
                vec![
                    Value::String("idx".to_string()),
                    Value::String("id".to_string()),
                ],
            ],
        );
        let mut table = Table::new("items");
        collect_indexes(&mut rows, &mut table).await?;
        assert_eq!(table.indexes().len(), 1);
        assert!(table.get_index("idx").is_some());
        Ok(())
    }

    #[test]
    fn group_foreign_keys_keeps_unnamed_fks_separate() {
        let rows = vec![
            (
                "fk_named".to_string(),
                2,
                "b".to_string(),
                "parent1".to_string(),
                "pb".to_string(),
            ),
            (
                "fk_named".to_string(),
                1,
                "a".to_string(),
                "parent1".to_string(),
                "pa".to_string(),
            ),
            // First unnamed composite FK referencing parent2
            (
                String::new(),
                1,
                "c1".to_string(),
                "parent2".to_string(),
                "p1".to_string(),
            ),
            (
                String::new(),
                2,
                "c2".to_string(),
                "parent2".to_string(),
                "p2".to_string(),
            ),
            // Second unnamed FK ALSO referencing parent2 (KEY_SEQ resets to 1)
            (
                String::new(),
                1,
                "d1".to_string(),
                "parent2".to_string(),
                "p1".to_string(),
            ),
            // Third unnamed FK referencing parent3
            (
                String::new(),
                1,
                "e1".to_string(),
                "parent3".to_string(),
                "id".to_string(),
            ),
        ];

        let fks = group_foreign_keys("child", rows);
        assert_eq!(fks.len(), 4);
        assert_eq!(fks[0].name(), "fk_named");
        assert_eq!(fks[0].columns(), &["a", "b"]);
        assert_eq!(fks[0].referenced_columns(), &["pa", "pb"]);

        assert_eq!(fks[1].name(), "child_c1_c2_fk_0");
        assert_eq!(fks[1].referenced_table(), "parent2");
        assert_eq!(fks[1].columns(), &["c1", "c2"]);
        assert_eq!(fks[1].referenced_columns(), &["p1", "p2"]);

        assert_eq!(fks[2].name(), "child_d1_fk_1");
        assert_eq!(fks[2].referenced_table(), "parent2");
        assert_eq!(fks[2].columns(), &["d1"]);
        assert_eq!(fks[2].referenced_columns(), &["p1"]);

        assert_eq!(fks[3].name(), "child_e1_fk_2");
        assert_eq!(fks[3].referenced_table(), "parent3");
        assert_eq!(fks[3].columns(), &["e1"]);

        let names: HashSet<&str> = fks.iter().map(ForeignKey::name).collect();
        assert_eq!(names.len(), 4);
        assert!(names.iter().all(|name| !name.is_empty()));

        let mut table = Table::new("child");
        for fk in fks {
            table.add_foreign_key(fk);
        }
        assert_eq!(table.foreign_keys().count(), 4);
    }

    #[test]
    fn group_foreign_keys_avoids_named_fk_collisions() {
        let rows = vec![
            (
                "child_c1_fk_0".to_string(),
                1,
                "c1".to_string(),
                "parent1".to_string(),
                "id".to_string(),
            ),
            (
                String::new(),
                1,
                "c1".to_string(),
                "parent2".to_string(),
                "id".to_string(),
            ),
            (
                String::new(),
                1,
                "c1".to_string(),
                "parent3".to_string(),
                "id".to_string(),
            ),
        ];

        let fks = group_foreign_keys("child", rows);
        assert_eq!(fks.len(), 3);
        assert_eq!(fks[0].name(), "child_c1_fk_0");
        assert_eq!(fks[1].name(), "child_c1_fk_1");
        assert_eq!(fks[2].name(), "child_c1_fk_2");

        let mut table = Table::new("child");
        for fk in fks {
            table.add_foreign_key(fk);
        }
        assert_eq!(table.foreign_keys().count(), 3);
    }
}
