use crate::driver::{Connection as FlightSqlConnection, convert_flight_info_to_query_result};
use arrow_flight::sql::CommandGetDbSchemas;
use rsql_driver::Error::IoError;
use rsql_driver::{Catalog, Metadata, QueryResultExt, Result, Schema, TypedConnection};
use std::collections::HashMap;

pub(crate) async fn get_metadata(connection: &mut FlightSqlConnection) -> Result<Metadata> {
    let mut metadata = Metadata::with_dialect(connection.dialect());

    retrieve_catalogs(connection, &mut metadata).await?;
    retrieve_schemas(connection, &mut metadata).await?;

    Ok(metadata)
}

async fn retrieve_catalogs(
    connection: &mut FlightSqlConnection,
    metadata: &mut Metadata,
) -> Result<()> {
    let client = connection.client_mut();
    let flight_info = client
        .get_catalogs()
        .await
        .map_err(|error| IoError(error.to_string()))?;
    let mut query_result = convert_flight_info_to_query_result(client, flight_info).await?;

    let mut catalogs = Vec::new();
    while let Some(row) = query_result.next().await? {
        let Ok(name) = row.get_ref(0) else {
            continue;
        };
        let catalog = Catalog::new(name.to_string(), false);
        catalogs.push(catalog);
    }

    catalogs.sort_by_key(|catalog| catalog.name().to_ascii_lowercase());
    for catalog in catalogs {
        metadata.add(catalog);
    }

    Ok(())
}

async fn retrieve_schemas(
    connection: &mut FlightSqlConnection,
    metadata: &mut Metadata,
) -> Result<()> {
    let client = connection.client_mut();
    let request = CommandGetDbSchemas {
        catalog: None,
        db_schema_filter_pattern: None,
    };
    let flight_info = client
        .get_db_schemas(request)
        .await
        .map_err(|error| IoError(error.to_string()))?;
    let mut query_result = convert_flight_info_to_query_result(client, flight_info).await?;

    let mut schema_map = HashMap::<String, Vec<Schema>>::new();
    while let Some(row) = query_result.next().await? {
        let (Ok(catalog_name), Ok(schema_name)) = (row.get_ref(0), row.get_ref(1)) else {
            continue;
        };
        let catalog_name = catalog_name.to_string();
        let schema = Schema::new(schema_name.to_string(), false);
        schema_map.entry(catalog_name).or_default().push(schema);
    }

    let mut catalogs = schema_map.keys().cloned().collect::<Vec<_>>();
    catalogs.sort_by_key(|name| name.to_ascii_lowercase());

    let first_catalog = catalogs.first().cloned().unwrap_or_default();
    for catalog_name in catalogs {
        let Some(catalog) = metadata.get_mut(&catalog_name) else {
            continue;
        };

        if catalog.name() == first_catalog {
            catalog.set_current(true);
        }

        if let Some(mut schemas) = schema_map.remove(catalog.name()) {
            schemas.sort_by_key(|schema| schema.name().to_ascii_lowercase());
            for schema in schemas {
                catalog.add(schema);
            }
        }
    }

    Ok(())
}
