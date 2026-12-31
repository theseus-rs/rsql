use aws_sdk_dynamodb::Client;
use rsql_driver::{Catalog, Column, Error, Index, Metadata, PrimaryKey, Result, Schema, Table};
use std::collections::HashSet;

pub(crate) async fn populate_metadata(metadata: &mut Metadata, client: &Client) -> Result<()> {
    let mut schema = Schema::new("dynamodb", true);
    retrieve_tables(client, &mut schema).await?;
    let mut catalog = Catalog::new("default", true);
    catalog.add(schema);
    metadata.add(catalog);
    Ok(())
}

const MAX_LIST_TABLES_PAGES: usize = 10_000;
const MAX_EMPTY_LIST_TABLES_PAGES: usize = 100;

async fn list_all_table_names(client: &Client) -> Result<Vec<String>> {
    let mut table_names = Vec::new();
    let mut exclusive_start_table_name: Option<String> = None;
    let mut seen_tokens: HashSet<String> = HashSet::new();
    let mut pages_fetched = 0usize;
    let mut empty_pages = 0usize;

    loop {
        pages_fetched += 1;
        if pages_fetched > MAX_LIST_TABLES_PAGES {
            return Err(Error::io(format!(
                "DynamoDB ListTables exceeded maximum page limit ({MAX_LIST_TABLES_PAGES})"
            )));
        }
        let mut request = client.list_tables();
        if let Some(start) = exclusive_start_table_name.take() {
            request = request.exclusive_start_table_name(start);
        }
        let response = request
            .send()
            .await
            .map_err(|error| Error::io(format!("{error:?}")))?;
        let page_tables = response.table_names();
        table_names.extend(page_tables.iter().cloned());
        match response.last_evaluated_table_name() {
            Some(last) if !last.is_empty() => {
                if !seen_tokens.insert(last.to_string()) {
                    return Err(Error::io(
                        "DynamoDB ListTables returned a repeated pagination token",
                    ));
                }
                if page_tables.is_empty() {
                    empty_pages += 1;
                    if empty_pages >= MAX_EMPTY_LIST_TABLES_PAGES {
                        return Err(Error::io(
                            "DynamoDB ListTables returned too many consecutive empty pages",
                        ));
                    }
                } else {
                    empty_pages = 0;
                }
                exclusive_start_table_name = Some(last.to_string());
            }
            _ => break,
        }
    }
    Ok(table_names)
}

async fn retrieve_tables(client: &Client, schema: &mut Schema) -> Result<()> {
    let table_names = list_all_table_names(client).await?;

    for table_name in &table_names {
        let table_description = client
            .describe_table()
            .table_name(table_name)
            .send()
            .await
            .map_err(|error| Error::io(format!("{error:?}")))?;

        if let Some(description) = table_description.table() {
            let mut table = Table::new(table_name);
            let key_schema = description.key_schema();
            let key_names: HashSet<&str> = key_schema
                .iter()
                .map(|k| k.attribute_name.as_str())
                .collect();

            for attribute in description.attribute_definitions() {
                let name = attribute.attribute_name.clone();
                let data_type = attribute.attribute_type.to_string();
                let not_null = key_names.contains(name.as_str());
                let column = Column::new(name, data_type, not_null, None);
                table.add_column(column);
            }

            let pk_columns: Vec<String> = key_schema
                .iter()
                .map(|key| key.attribute_name.clone())
                .collect();
            if !pk_columns.is_empty() {
                table.set_primary_key(PrimaryKey::new("PRIMARY".to_string(), pk_columns, false));
            }

            let single_hash_key = key_schema.len() == 1;
            for key in key_schema {
                let key_name = key.attribute_name.clone();
                let key_type = key.key_type.to_string();
                let unique = single_hash_key && key_type == "HASH";
                let index = Index::new(key_name.clone(), vec![key_name], unique);
                table.add_index(index);
            }

            for gsi in description.global_secondary_indexes() {
                if let Some(idx_name) = gsi.index_name() {
                    let cols: Vec<String> = gsi
                        .key_schema()
                        .iter()
                        .map(|k| k.attribute_name.clone())
                        .collect();
                    table.add_index(Index::new(idx_name.to_string(), cols, false));
                }
            }

            for lsi in description.local_secondary_indexes() {
                if let Some(idx_name) = lsi.index_name() {
                    let cols: Vec<String> = lsi
                        .key_schema()
                        .iter()
                        .map(|k| k.attribute_name.clone())
                        .collect();
                    table.add_index(Index::new(idx_name.to_string(), cols, false));
                }
            }

            schema.add(table);
        }
    }
    Ok(())
}
