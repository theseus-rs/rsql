use crate::Connection;
use rsql_driver::{Catalog, Column, Error, Metadata, Result, Schema, Table, TypedConnection, View};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct CatalogListResponse {
    #[serde(default)]
    catalogs: Vec<CatalogInfo>,
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CatalogInfo {
    name: String,
}

#[derive(Debug, Deserialize)]
struct SchemaListResponse {
    #[serde(default)]
    schemas: Vec<SchemaInfo>,
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SchemaInfo {
    name: String,
}

#[derive(Debug, Deserialize)]
struct TableListResponse {
    #[serde(default)]
    tables: Vec<TableInfo>,
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TableInfo {
    name: String,
    table_type: Option<String>,
    #[serde(default)]
    columns: Vec<ColumnInfo>,
}

#[derive(Debug, Deserialize)]
struct ColumnInfo {
    name: String,
    type_text: Option<String>,
    type_name: Option<String>,
    nullable: Option<bool>,
}

pub(crate) async fn get_metadata(connection: &Connection) -> Result<Metadata> {
    let mut metadata = Metadata::with_dialect(connection.dialect());
    let current_catalog = connection.current_catalog();
    let current_schema = connection.current_schema();

    let mut catalog_names = list_catalogs(connection).await?;
    catalog_names.sort_unstable();

    for catalog_name in catalog_names {
        let is_current_catalog = current_catalog == Some(catalog_name.as_str());
        let mut catalog = Catalog::new(&catalog_name, is_current_catalog);
        if is_current_catalog || current_catalog.is_none() {
            populate_catalog(connection, &mut catalog, current_schema).await?;
        }
        metadata.add(catalog);
    }

    Ok(metadata)
}

const MAX_METADATA_PAGES: usize = 10_000;
const MAX_CONSECUTIVE_EMPTY_PAGES: usize = 16;

async fn list_catalogs(connection: &Connection) -> Result<Vec<String>> {
    let url = format!("{}/api/2.1/unity-catalog/catalogs", connection.base_url());
    let mut names = Vec::new();
    let mut page_token: Option<String> = None;
    let mut seen_tokens = std::collections::HashSet::new();
    let mut pages = 0usize;
    let mut consecutive_empty = 0usize;

    loop {
        pages += 1;
        if pages > MAX_METADATA_PAGES {
            return Err(Error::io(format!(
                "Databricks catalog listing exceeded maximum page limit ({MAX_METADATA_PAGES})"
            )));
        }
        let mut query = Vec::new();
        if let Some(token) = &page_token {
            query.push(("page_token", token.as_str()));
        }
        let response: CatalogListResponse = connection.get_json(&url, &query).await?;
        if response.catalogs.is_empty() {
            consecutive_empty += 1;
            if consecutive_empty > MAX_CONSECUTIVE_EMPTY_PAGES {
                return Err(Error::io(
                    "Databricks catalog listing exceeded maximum consecutive empty pages"
                        .to_string(),
                ));
            }
        } else {
            consecutive_empty = 0;
        }
        names.extend(response.catalogs.into_iter().map(|c| c.name));
        if let Some(next) = response.next_page_token
            && !next.is_empty()
        {
            if !seen_tokens.insert(next.clone()) {
                return Err(Error::io(
                    "Databricks catalog listing returned a repeated pagination token".to_string(),
                ));
            }
            page_token = Some(next);
        } else {
            break;
        }
    }

    Ok(names)
}

async fn populate_catalog(
    connection: &Connection,
    catalog: &mut Catalog,
    current_schema: Option<&str>,
) -> Result<()> {
    let schema_url = format!("{}/api/2.1/unity-catalog/schemas", connection.base_url());
    let mut schema_names = Vec::new();
    let mut page_token: Option<String> = None;
    let mut seen_tokens = std::collections::HashSet::new();
    let mut pages = 0usize;
    let mut consecutive_empty = 0usize;

    loop {
        pages += 1;
        if pages > MAX_METADATA_PAGES {
            return Err(Error::io(format!(
                "Databricks schema listing exceeded maximum page limit ({MAX_METADATA_PAGES})"
            )));
        }
        let mut query = vec![("catalog_name", catalog.name())];
        if let Some(token) = &page_token {
            query.push(("page_token", token.as_str()));
        }
        let response: SchemaListResponse = connection.get_json(&schema_url, &query).await?;
        if response.schemas.is_empty() {
            consecutive_empty += 1;
            if consecutive_empty > MAX_CONSECUTIVE_EMPTY_PAGES {
                return Err(Error::io(
                    "Databricks schema listing exceeded maximum consecutive empty pages"
                        .to_string(),
                ));
            }
        } else {
            consecutive_empty = 0;
        }
        schema_names.extend(response.schemas.into_iter().map(|s| s.name));
        if let Some(next) = response.next_page_token
            && !next.is_empty()
        {
            if !seen_tokens.insert(next.clone()) {
                return Err(Error::io(
                    "Databricks schema listing returned a repeated pagination token".to_string(),
                ));
            }
            page_token = Some(next);
        } else {
            break;
        }
    }
    schema_names.sort_unstable();

    for schema_name in schema_names {
        let is_current_schema = current_schema == Some(schema_name.as_str());
        let mut schema = Schema::new(&schema_name, is_current_schema);
        if is_current_schema || current_schema.is_none() {
            populate_schema(connection, catalog.name(), &mut schema).await?;
        }
        catalog.add(schema);
    }

    Ok(())
}

async fn populate_schema(
    connection: &Connection,
    catalog_name: &str,
    schema: &mut Schema,
) -> Result<()> {
    let table_url = format!("{}/api/2.1/unity-catalog/tables", connection.base_url());
    let mut tables = Vec::new();
    let mut page_token: Option<String> = None;
    let mut seen_tokens = std::collections::HashSet::new();
    let mut pages = 0usize;
    let mut consecutive_empty = 0usize;

    loop {
        pages += 1;
        if pages > MAX_METADATA_PAGES {
            return Err(Error::io(format!(
                "Databricks table listing exceeded maximum page limit ({MAX_METADATA_PAGES})"
            )));
        }
        let mut query = vec![
            ("catalog_name", catalog_name),
            ("schema_name", schema.name()),
        ];
        if let Some(token) = &page_token {
            query.push(("page_token", token.as_str()));
        }
        let response: TableListResponse = connection.get_json(&table_url, &query).await?;
        if response.tables.is_empty() {
            consecutive_empty += 1;
            if consecutive_empty > MAX_CONSECUTIVE_EMPTY_PAGES {
                return Err(Error::io(
                    "Databricks table listing exceeded maximum consecutive empty pages".to_string(),
                ));
            }
        } else {
            consecutive_empty = 0;
        }
        tables.extend(response.tables);
        if let Some(next) = response.next_page_token
            && !next.is_empty()
        {
            if !seen_tokens.insert(next.clone()) {
                return Err(Error::io(
                    "Databricks table listing returned a repeated pagination token".to_string(),
                ));
            }
            page_token = Some(next);
        } else {
            break;
        }
    }
    tables.sort_unstable_by(|a, b| a.name.cmp(&b.name));

    for info in tables {
        let columns: Vec<Column> = info
            .columns
            .into_iter()
            .map(|col| {
                let data_type = col
                    .type_text
                    .or(col.type_name)
                    .unwrap_or_else(|| "STRING".to_string());
                let not_null = col.nullable == Some(false);
                Column::new(col.name, data_type, not_null, None::<String>)
            })
            .collect();

        let is_view = info.table_type.as_deref().is_some_and(|t| {
            t.eq_ignore_ascii_case("VIEW") || t.eq_ignore_ascii_case("MATERIALIZED_VIEW")
        });
        if is_view {
            let mut view = View::new(info.name);
            for column in columns {
                view.add_column(column);
            }
            schema.add_view(view);
        } else {
            let mut table = Table::new(info.name);
            for column in columns {
                table.add_column(column);
            }
            schema.add(table);
        }
    }

    Ok(())
}
