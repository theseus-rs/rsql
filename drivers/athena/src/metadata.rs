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

async fn list_catalogs(client: &Client) -> Result<Vec<String>> {
    let mut names = Vec::new();
    let mut next_token: Option<String> = None;

    loop {
        let response = client
            .list_data_catalogs()
            .set_next_token(next_token)
            .send()
            .await
            .map_err(|error| Error::io(format!("{error:?}")))?;
        for summary in response.data_catalogs_summary() {
            if let Some(name) = summary.catalog_name() {
                names.push(name.to_string());
            }
        }
        if let Some(token) = response.next_token
            && !token.is_empty()
        {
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

    loop {
        let response = client
            .list_databases()
            .catalog_name(catalog.name())
            .set_next_token(next_token)
            .send()
            .await
            .map_err(|error| Error::io(format!("{error:?}")))?;
        for db in response.database_list() {
            db_names.push(db.name().to_string());
        }
        if let Some(token) = response.next_token
            && !token.is_empty()
        {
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

async fn populate_database(client: &Client, catalog_name: &str, schema: &mut Schema) -> Result<()> {
    let mut next_token: Option<String> = None;
    let mut tables = Vec::new();

    loop {
        let result = client
            .list_table_metadata()
            .catalog_name(catalog_name)
            .database_name(schema.name())
            .set_next_token(next_token)
            .send()
            .await;

        let response = match result {
            Ok(resp) => resp,
            Err(error)
                if error
                    .raw_response()
                    .is_some_and(|raw| matches!(raw.status().as_u16(), 500 | 501)) =>
            {
                let status = error.raw_response().map_or(0, |raw| raw.status().as_u16());
                debug!(
                    catalog = catalog_name,
                    database = schema.name(),
                    status,
                    "skipping Athena table metadata"
                );
                return Ok(());
            }
            Err(error) => return Err(Error::io(format!("{error:?}"))),
        };

        tables.extend(response.table_metadata_list.unwrap_or_default());
        if let Some(token) = response.next_token
            && !token.is_empty()
        {
            next_token = Some(token);
        } else {
            break;
        }
    }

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
