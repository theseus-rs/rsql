use crate::Connection;
use crate::convert::type_name;
use rsql_driver::{
    Catalog, Column, Index, Metadata, PrimaryKey, QueryResultExt, Result, Row, Schema, Table,
    TypedConnectionExt, Value, ValueRef, View,
};
use scylla::cluster::metadata::{ColumnKind, MaterializedView};

const SECONDARY_INDEX_QUERY: &str =
    "SELECT keyspace_name, table_name, index_name, options FROM system_schema.indexes";

pub(crate) async fn get_metadata(connection: &mut Connection) -> Result<Metadata> {
    let session = connection.session()?;
    let current_keyspace = session
        .get_session()
        .get_keyspace()
        .map(|keyspace| keyspace.to_string());
    let state = session.get_session().get_cluster_state();
    let catalog_name = if state.cluster_name().is_empty() {
        "scylladb".to_string()
    } else {
        state.cluster_name().to_string()
    };

    let mut catalog = Catalog::new(&catalog_name, true);
    let mut keyspaces = state.keyspaces_iter().collect::<Vec<_>>();
    keyspaces.sort_unstable_by(|left, right| left.0.cmp(right.0));
    for (keyspace_name, keyspace) in keyspaces {
        let mut schema = Schema::new(
            keyspace_name,
            current_keyspace.as_deref() == Some(keyspace_name),
        );

        let mut tables = keyspace.tables.iter().collect::<Vec<_>>();
        tables.sort_unstable_by(|left, right| left.0.cmp(right.0));
        for (table_name, table_metadata) in tables {
            schema.add(table(table_name, table_metadata));
        }

        let mut views = keyspace.views.iter().collect::<Vec<_>>();
        views.sort_unstable_by(|left, right| left.0.cmp(right.0));
        for (view_name, view_metadata) in views {
            schema.add_view(view(view_name, view_metadata));
        }
        catalog.add(schema);
    }
    drop(state);

    let mut indexes = connection.query(SECONDARY_INDEX_QUERY, ()).await?;
    add_secondary_indexes(&mut indexes, &mut catalog).await?;
    let mut metadata = Metadata::new();
    metadata.add(catalog);
    Ok(metadata)
}

fn table(name: &str, source: &scylla::cluster::metadata::Table) -> Table {
    let mut table = Table::new(name);
    let mut columns = source.columns.iter().collect::<Vec<_>>();
    columns.sort_unstable_by(|left, right| left.0.cmp(right.0));
    for (column_name, column) in columns {
        let not_null = matches!(
            column.kind,
            ColumnKind::PartitionKey | ColumnKind::Clustering
        );
        table.add_column(Column::new(
            column_name.clone(),
            type_name(&column.typ),
            not_null,
            None::<String>,
        ));
    }

    let primary_columns = source
        .partition_key
        .iter()
        .chain(&source.clustering_key)
        .cloned()
        .collect::<Vec<_>>();
    add_primary_key(&mut table, primary_columns);
    table
}

fn add_primary_key(table: &mut Table, primary_columns: Vec<String>) {
    if !primary_columns.is_empty() {
        table.set_primary_key(PrimaryKey::new(
            "PRIMARY".to_string(),
            primary_columns.clone(),
            false,
        ));
        table.add_index(Index::new("PRIMARY".to_string(), primary_columns, true));
    }
}

fn view(name: &str, source: &MaterializedView) -> View {
    let mut view = View::new(name);
    let mut columns = source.view_metadata.columns.iter().collect::<Vec<_>>();
    columns.sort_unstable_by(|left, right| left.0.cmp(right.0));
    for (column_name, column) in columns {
        let not_null = matches!(
            column.kind,
            ColumnKind::PartitionKey | ColumnKind::Clustering
        );
        view.add_column(Column::new(
            column_name.clone(),
            type_name(&column.typ),
            not_null,
            None::<String>,
        ));
    }
    view
}

async fn add_secondary_indexes(
    query_result: &mut impl QueryResultExt,
    catalog: &mut Catalog,
) -> Result<()> {
    let mut indexes = Vec::new();
    let target_key = Value::String("target".to_string());
    while let Some(row) = query_result.next().await? {
        let (
            Ok(ValueRef::Str(keyspace)),
            Ok(ValueRef::Str(table)),
            Ok(ValueRef::Str(name)),
            Ok(ValueRef::Map(options)),
        ) = (
            row.get_ref(0),
            row.get_ref(1),
            row.get_ref(2),
            row.get_ref(3),
        )
        else {
            continue;
        };
        let Some(Value::String(target)) = options.get(&target_key) else {
            continue;
        };
        indexes.push((
            keyspace.to_string(),
            table.to_string(),
            name.to_string(),
            index_column(target),
        ));
    }
    indexes.sort_unstable();

    for (keyspace, table_name, index_name, column) in indexes {
        if let Some(table) = catalog
            .get_mut(&keyspace)
            .and_then(|schema| schema.get_mut(&table_name))
        {
            table.add_index(Index::new(index_name, vec![column], false));
        }
    }
    Ok(())
}

fn index_column(target: &str) -> String {
    let target = target.trim();
    let inner = ["keys", "values", "entries", "full"]
        .iter()
        .find_map(|prefix| {
            let value = target
                .strip_prefix(prefix)
                .and_then(|value| value.strip_prefix('('))?;
            value.strip_suffix(')')
        })
        .unwrap_or(target)
        .trim();
    inner
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .unwrap_or(inner)
        .replace("\"\"", "\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_index_columns() {
        assert_eq!(index_column("email"), "email");
        assert_eq!(index_column("  email  "), "email");
        assert_eq!(index_column("keys(attrs)"), "attrs");
        assert_eq!(index_column("values(tags)"), "tags");
        assert_eq!(index_column("entries(pairs)"), "pairs");
        assert_eq!(index_column("full(\"Mixed Name\")"), "Mixed Name");
        assert_eq!(index_column("keys(\"a\"\"b\")"), "a\"b");
    }

    #[tokio::test]
    async fn ignores_missing_index_targets_and_stale_tables() -> Result<()> {
        let mut catalog = Catalog::new("cluster", true);
        let mut schema = Schema::new("ks", true);
        let mut users = Table::new("users");
        add_primary_key(&mut users, Vec::new());
        assert!(users.primary_key().is_none());
        schema.add(users);
        catalog.add(schema);
        let target = Value::Map(Box::new(indexmap::IndexMap::from([(
            Value::String("target".into()),
            Value::String("email".into()),
        )])));
        let mut result = rsql_driver::MemoryQueryResult::new(
            ["ks", "table", "name", "options"]
                .map(str::to_owned)
                .to_vec(),
            vec![
                vec![Value::Null; 4],
                vec![
                    Value::String("ks".into()),
                    Value::String("users".into()),
                    Value::String("bad".into()),
                    Value::Map(Box::default()),
                ],
                vec![
                    Value::String("ks".into()),
                    Value::String("dropped".into()),
                    Value::String("old".into()),
                    target.clone(),
                ],
                vec![
                    Value::String("ks".into()),
                    Value::String("users".into()),
                    Value::String("mail".into()),
                    target,
                ],
            ],
        );
        add_secondary_indexes(&mut result, &mut catalog).await?;
        let users = catalog.get("ks").unwrap().get("users").unwrap();
        assert!(users.get_index("bad").is_none());
        assert_eq!(users.get_index("mail").unwrap().columns(), ["email"]);
        Ok(())
    }
}
