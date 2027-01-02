use crate::Connection;
use rsql_driver::{
    Catalog, Column, Metadata, QueryResultExt, Result, Row, Schema, Table, TypedConnection,
    TypedConnectionExt, ValueRef, View,
};

pub(crate) async fn get_metadata(connection: &mut Connection) -> Result<Metadata> {
    let mut metadata = Metadata::with_dialect(connection.dialect());
    let current_catalog = connection.current_catalog();
    let current_schema = connection.current_schema();

    let catalog_names = fetch_catalogs(connection).await?;
    let populate_all_non_system = current_catalog.is_none();
    for name in catalog_names {
        let is_current = current_catalog.as_deref() == Some(name.as_str());
        let mut catalog = Catalog::new(&name, is_current);
        if is_current || (populate_all_non_system && !name.eq_ignore_ascii_case("system")) {
            populate_catalog(connection, &mut catalog, current_schema.as_deref()).await?;
        }
        metadata.add(catalog);
    }

    Ok(metadata)
}

async fn fetch_catalogs(connection: &mut Connection) -> Result<Vec<String>> {
    let mut result = connection.query("SHOW CATALOGS", ()).await?;
    let mut names = Vec::new();
    while let Some(row) = result.next().await? {
        if let ValueRef::Str(name) = row.get_ref(0)? {
            names.push(name.to_string());
        }
    }
    names.sort_unstable();
    Ok(names)
}

async fn populate_catalog(
    connection: &mut Connection,
    catalog: &mut Catalog,
    current_schema: Option<&str>,
) -> Result<()> {
    let quoted_catalog = quote_identifier(catalog.name());

    let schema_sql = format!(
        "SELECT schema_name FROM {quoted_catalog}.information_schema.schemata ORDER BY schema_name"
    );
    let mut schema_rows = connection.query(&schema_sql, ()).await?;
    while let Some(row) = schema_rows.next().await? {
        if let ValueRef::Str(name) = row.get_ref(0)? {
            let is_current = current_schema == Some(name);
            catalog.add(Schema::new(name, is_current));
        }
    }
    drop(schema_rows);

    let table_sql = format!(
        "SELECT table_schema, table_name, table_type \
         FROM {quoted_catalog}.information_schema.tables \
         ORDER BY table_schema, table_name"
    );
    let mut table_rows = connection.query(&table_sql, ()).await?;
    while let Some(row) = table_rows.next().await? {
        let (ValueRef::Str(schema_name), ValueRef::Str(table_name), ValueRef::Str(table_type)) =
            (row.get_ref(0)?, row.get_ref(1)?, row.get_ref(2)?)
        else {
            continue;
        };
        let Some(schema) = catalog.get_mut(schema_name) else {
            continue;
        };
        if table_type.eq_ignore_ascii_case("VIEW") {
            schema.add_view(View::new(table_name));
        } else {
            schema.add(Table::new(table_name));
        }
    }
    drop(table_rows);

    let column_sql = format!(
        "SELECT table_schema, table_name, column_name, data_type, is_nullable, column_default \
         FROM {quoted_catalog}.information_schema.columns \
         ORDER BY table_schema, table_name, ordinal_position"
    );
    let mut column_rows = connection.query(&column_sql, ()).await?;
    while let Some(row) = column_rows.next().await? {
        let (
            ValueRef::Str(schema_name),
            ValueRef::Str(table_name),
            ValueRef::Str(column_name),
            ValueRef::Str(data_type),
            ValueRef::Str(is_nullable),
            default_ref,
        ) = (
            row.get_ref(0)?,
            row.get_ref(1)?,
            row.get_ref(2)?,
            row.get_ref(3)?,
            row.get_ref(4)?,
            row.get_ref(5)?,
        )
        else {
            continue;
        };
        let not_null = is_nullable.eq_ignore_ascii_case("NO");
        let default = match default_ref {
            ValueRef::Null => None,
            value => Some(value.to_string()),
        };
        let column = Column::new(column_name, data_type, not_null, default.as_deref());
        if let Some(schema) = catalog.get_mut(schema_name) {
            if let Some(table) = schema.get_mut(table_name) {
                table.add_column(column);
            } else if let Some(view) = schema.get_view_mut(table_name) {
                view.add_column(column);
            }
        }
    }

    Ok(())
}

fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_quote_identifier() {
        assert_eq!(quote_identifier("memory"), "\"memory\"");
        assert_eq!(quote_identifier("my\"cat"), "\"my\"\"cat\"");
    }
}
