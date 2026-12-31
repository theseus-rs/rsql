use crate::Connection;
use crate::connection::encode_path_segment;
use crate::results::TableSchema;
use rsql_driver::{Catalog, Column, Error, Metadata, Result, Schema, Table, TypedConnection, View};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct DatasetListResponse {
    #[serde(default)]
    datasets: Vec<DatasetListEntry>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DatasetListEntry {
    #[serde(rename = "datasetReference")]
    dataset_reference: DatasetReference,
}

#[derive(Debug, Deserialize)]
struct DatasetReference {
    #[serde(rename = "datasetId")]
    dataset_id: String,
}

#[derive(Debug, Deserialize)]
struct TableListResponse {
    #[serde(default)]
    tables: Vec<TableListEntry>,
    #[serde(rename = "nextPageToken")]
    next_page_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TableListEntry {
    #[serde(rename = "tableReference")]
    table_reference: TableReference,
    #[serde(rename = "type")]
    table_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TableReference {
    #[serde(rename = "tableId")]
    table_id: String,
}

#[derive(Debug, Deserialize)]
struct TableResource {
    #[serde(rename = "type")]
    table_type: Option<String>,
    schema: Option<TableSchema>,
}

pub(crate) async fn get_metadata(connection: &Connection) -> Result<Metadata> {
    let mut metadata = Metadata::with_dialect(connection.dialect());
    let project = connection.project();
    let current_dataset = connection.default_dataset();
    let mut catalog = Catalog::new(project, true);

    let mut dataset_ids = list_datasets(connection).await?;
    dataset_ids.sort_unstable();

    for dataset_id in dataset_ids {
        let is_current = current_dataset == Some(dataset_id.as_str());
        let mut schema = Schema::new(&dataset_id, is_current);
        if is_current || current_dataset.is_none() {
            populate_dataset(connection, &dataset_id, &mut schema).await?;
        }
        catalog.add(schema);
    }

    metadata.add(catalog);
    Ok(metadata)
}

const MAX_METADATA_PAGES: usize = 10_000;
const MAX_CONSECUTIVE_EMPTY_PAGES: usize = 16;

async fn list_datasets(connection: &Connection) -> Result<Vec<String>> {
    let encoded_project = encode_path_segment(connection.project());
    let url = format!(
        "{}/bigquery/v2/projects/{encoded_project}/datasets",
        connection.base_url()
    );
    let mut names = Vec::new();
    let mut page_token: Option<String> = None;
    let mut seen_tokens = std::collections::HashSet::new();
    let mut pages = 0usize;
    let mut consecutive_empty = 0usize;

    loop {
        pages += 1;
        if pages > MAX_METADATA_PAGES {
            return Err(Error::io(format!(
                "BigQuery dataset listing exceeded maximum page limit ({MAX_METADATA_PAGES})"
            )));
        }
        let mut query = Vec::new();
        if let Some(token) = &page_token {
            query.push(("pageToken", token.as_str()));
        }
        let response: DatasetListResponse = connection.get_json(&url, &query).await?;
        if response.datasets.is_empty() {
            consecutive_empty += 1;
            if consecutive_empty > MAX_CONSECUTIVE_EMPTY_PAGES {
                return Err(Error::io(
                    "BigQuery dataset listing exceeded maximum consecutive empty pages".to_string(),
                ));
            }
        } else {
            consecutive_empty = 0;
        }
        for entry in response.datasets {
            names.push(entry.dataset_reference.dataset_id);
        }
        if let Some(next) = response.next_page_token
            && !next.is_empty()
        {
            if !seen_tokens.insert(next.clone()) {
                return Err(Error::io(
                    "BigQuery dataset listing returned a repeated pagination token".to_string(),
                ));
            }
            page_token = Some(next);
        } else {
            break;
        }
    }

    Ok(names)
}

async fn list_tables(connection: &Connection, list_url: &str) -> Result<Vec<TableListEntry>> {
    let mut entries = Vec::new();
    let mut page_token: Option<String> = None;
    let mut seen_tokens = std::collections::HashSet::new();
    let mut pages = 0usize;
    let mut consecutive_empty = 0usize;

    loop {
        pages += 1;
        if pages > MAX_METADATA_PAGES {
            return Err(Error::io(format!(
                "BigQuery table listing exceeded maximum page limit ({MAX_METADATA_PAGES})"
            )));
        }
        let mut query = Vec::new();
        if let Some(token) = &page_token {
            query.push(("pageToken", token.as_str()));
        }
        let response: TableListResponse = connection.get_json(list_url, &query).await?;
        if response.tables.is_empty() {
            consecutive_empty += 1;
            if consecutive_empty > MAX_CONSECUTIVE_EMPTY_PAGES {
                return Err(Error::io(
                    "BigQuery table listing exceeded maximum consecutive empty pages".to_string(),
                ));
            }
        } else {
            consecutive_empty = 0;
        }
        entries.extend(response.tables);
        if let Some(next) = response.next_page_token
            && !next.is_empty()
        {
            if !seen_tokens.insert(next.clone()) {
                return Err(Error::io(
                    "BigQuery table listing returned a repeated pagination token".to_string(),
                ));
            }
            page_token = Some(next);
        } else {
            break;
        }
    }
    Ok(entries)
}

async fn populate_dataset(
    connection: &Connection,
    dataset_id: &str,
    schema: &mut Schema,
) -> Result<()> {
    let encoded_project = encode_path_segment(connection.project());
    let encoded_dataset = encode_path_segment(dataset_id);
    let list_url = format!(
        "{}/bigquery/v2/projects/{encoded_project}/datasets/{encoded_dataset}/tables",
        connection.base_url()
    );
    let mut entries = list_tables(connection, &list_url).await?;
    entries.sort_unstable_by(|a, b| a.table_reference.table_id.cmp(&b.table_reference.table_id));

    for entry in entries {
        let table_id = entry.table_reference.table_id;
        let encoded_table = encode_path_segment(&table_id);
        let table_url = format!("{list_url}/{encoded_table}");
        let resource: TableResource =
            connection
                .get_json(&table_url, &[])
                .await
                .map_err(|error| {
                    Error::io(format!(
                        "failed to describe BigQuery table {table_id}: {error}"
                    ))
                })?;
        let table_type = resource
            .table_type
            .as_deref()
            .or(entry.table_type.as_deref())
            .unwrap_or("TABLE");
        let fields = resource.schema.map_or_else(Vec::new, |s| s.fields);
        let columns: Vec<Column> = fields
            .into_iter()
            .map(|field| {
                let not_null = field
                    .mode
                    .as_deref()
                    .is_some_and(|m| m.eq_ignore_ascii_case("REQUIRED"));
                let type_name = if field
                    .mode
                    .as_deref()
                    .is_some_and(|m| m.eq_ignore_ascii_case("REPEATED"))
                {
                    format!("ARRAY<{}>", field.field_type)
                } else {
                    field.field_type
                };
                Column::new(field.name, type_name, not_null, None::<String>)
            })
            .collect();

        if table_type.eq_ignore_ascii_case("VIEW")
            || table_type.eq_ignore_ascii_case("MATERIALIZED_VIEW")
        {
            let mut view = View::new(table_id);
            for column in columns {
                view.add_column(column);
            }
            schema.add_view(view);
        } else {
            let mut table = Table::new(table_id);
            for column in columns {
                table.add_column(column);
            }
            schema.add(table);
        }
    }

    Ok(())
}
