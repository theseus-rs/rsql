use aws_sdk_athena::Client;
use rsql_driver::{Catalog, Column, Error, Metadata, Result, Schema, Table, View};
use tracing::debug;

pub(crate) async fn populate_metadata(
    metadata: &mut Metadata,
    client: &Client,
    current_catalog: &str,
    current_database: Option<&str>,
) -> Result<()> {
    let mut catalog_names = list_catalogs(client).await?;
    if !catalog_names.iter().any(|name| name == current_catalog) {
        catalog_names.push(current_catalog.to_string());
    }
    catalog_names.sort_unstable();

    for catalog_name in catalog_names {
        let is_current = catalog_name == current_catalog;
        let mut catalog = Catalog::new(&catalog_name, is_current);
        if is_current {
            populate_catalog(client, &mut catalog, current_database).await?;
        }
        metadata.add(catalog);
    }

    Ok(())
}

const MAX_METADATA_PAGES: usize = 10_000;
const MAX_CONSECUTIVE_EMPTY_PAGES: usize = 16;

async fn list_catalogs(client: &Client) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let mut next_token: Option<String> = None;
    let mut seen_tokens = std::collections::HashSet::new();
    let mut pages = 0usize;
    let mut consecutive_empty = 0usize;

    loop {
        pages += 1;
        if pages > MAX_METADATA_PAGES {
            return Err(Error::io(format!(
                "Athena catalog listing exceeded maximum page limit ({MAX_METADATA_PAGES})"
            )));
        }
        let response = client
            .list_data_catalogs()
            .set_next_token(next_token)
            .send()
            .await
            .map_err(|error| Error::io(format!("{error:?}")))?;
        let summaries = response.data_catalogs_summary();
        if summaries.is_empty() {
            consecutive_empty += 1;
            if consecutive_empty > MAX_CONSECUTIVE_EMPTY_PAGES {
                return Err(Error::io(
                    "Athena catalog listing exceeded maximum consecutive empty pages".to_string(),
                ));
            }
        } else {
            consecutive_empty = 0;
        }
        for summary in summaries {
            if let Some(name) = summary.catalog_name() {
                names.push(name.to_string());
            }
        }
        if let Some(token) = response.next_token
            && !token.is_empty()
        {
            if !seen_tokens.insert(token.clone()) {
                return Err(Error::io(
                    "Athena catalog listing returned a repeated pagination token".to_string(),
                ));
            }
            next_token = Some(token);
        } else {
            break;
        }
    }

    Ok(names)
}

async fn populate_catalog(
    client: &Client,
    catalog: &mut Catalog,
    current_database: Option<&str>,
) -> Result<()> {
    let mut db_names = Vec::new();
    let mut next_token: Option<String> = None;
    let mut seen_tokens = std::collections::HashSet::new();
    let mut pages = 0usize;
    let mut consecutive_empty = 0usize;

    loop {
        pages += 1;
        if pages > MAX_METADATA_PAGES {
            return Err(Error::io(format!(
                "Athena database listing exceeded maximum page limit ({MAX_METADATA_PAGES})"
            )));
        }
        let response = client
            .list_databases()
            .catalog_name(catalog.name())
            .set_next_token(next_token)
            .send()
            .await
            .map_err(|error| Error::io(format!("{error:?}")))?;
        let dbs = response.database_list();
        if dbs.is_empty() {
            consecutive_empty += 1;
            if consecutive_empty > MAX_CONSECUTIVE_EMPTY_PAGES {
                return Err(Error::io(
                    "Athena database listing exceeded maximum consecutive empty pages".to_string(),
                ));
            }
        } else {
            consecutive_empty = 0;
        }
        for db in dbs {
            db_names.push(db.name().to_string());
        }
        if let Some(token) = response.next_token
            && !token.is_empty()
        {
            if !seen_tokens.insert(token.clone()) {
                return Err(Error::io(
                    "Athena database listing returned a repeated pagination token".to_string(),
                ));
            }
            next_token = Some(token);
        } else {
            break;
        }
    }
    db_names.sort_unstable();

    for db_name in db_names {
        let is_current = current_database == Some(db_name.as_str());
        let mut schema = Schema::new(&db_name, is_current);
        if is_current || current_database.is_none() {
            populate_database(client, catalog.name(), &mut schema).await?;
        }
        catalog.add(schema);
    }

    Ok(())
}

async fn list_table_metadata(
    client: &Client,
    catalog_name: &str,
    database_name: &str,
) -> Result<Vec<aws_sdk_athena::types::TableMetadata>> {
    let mut next_token: Option<String> = None;
    let mut tables = Vec::new();
    let mut seen_tokens = std::collections::HashSet::new();
    let mut pages = 0usize;
    let mut consecutive_empty = 0usize;

    loop {
        pages += 1;
        if pages > MAX_METADATA_PAGES {
            return Err(Error::io(format!(
                "Athena table metadata listing exceeded maximum page limit ({MAX_METADATA_PAGES})"
            )));
        }
        let result = client
            .list_table_metadata()
            .catalog_name(catalog_name)
            .database_name(database_name)
            .set_next_token(next_token)
            .send()
            .await;

        let response = match result {
            Ok(resp) => resp,
            Err(error)
                if error
                    .raw_response()
                    .is_some_and(|raw| raw.status().as_u16() == 501) =>
            {
                debug!(
                    catalog = catalog_name,
                    database = database_name,
                    status = 501,
                    "skipping Athena table metadata (unsupported by endpoint)"
                );
                return Ok(Vec::new());
            }
            Err(error) => return Err(Error::io(format!("{error:?}"))),
        };

        let batch = response.table_metadata_list.unwrap_or_default();
        if batch.is_empty() {
            consecutive_empty += 1;
            if consecutive_empty > MAX_CONSECUTIVE_EMPTY_PAGES {
                return Err(Error::io(
                    "Athena table metadata listing exceeded maximum consecutive empty pages"
                        .to_string(),
                ));
            }
        } else {
            consecutive_empty = 0;
        }
        tables.extend(batch);
        if let Some(token) = response.next_token
            && !token.is_empty()
        {
            if !seen_tokens.insert(token.clone()) {
                return Err(Error::io(
                    "Athena table metadata listing returned a repeated pagination token"
                        .to_string(),
                ));
            }
            next_token = Some(token);
        } else {
            break;
        }
    }
    Ok(tables)
}

async fn populate_database(client: &Client, catalog_name: &str, schema: &mut Schema) -> Result<()> {
    let mut tables = list_table_metadata(client, catalog_name, schema.name()).await?;

    tables.sort_unstable_by(|a, b| a.name().cmp(b.name()));

    for meta in tables {
        let columns: Vec<Column> = meta
            .columns()
            .iter()
            .chain(meta.partition_keys())
            .map(|col| {
                let data_type = col.r#type().unwrap_or("string");
                Column::new(col.name(), data_type, false, None::<&str>)
            })
            .collect();

        let is_view = meta.table_type().is_some_and(|t| {
            t.eq_ignore_ascii_case("VIRTUAL_VIEW") || t.eq_ignore_ascii_case("VIEW")
        });
        if is_view {
            let mut view = View::new(meta.name());
            for column in columns {
                view.add_column(column);
            }
            schema.add_view(view);
        } else {
            let mut table = Table::new(meta.name());
            for column in columns {
                table.add_column(column);
            }
            schema.add(table);
        }
    }

    Ok(())
}
