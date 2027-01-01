use crate::driver::{Connection as FlightSqlConnection, convert_flight_info_to_query_result};
use arrow_flight::sql::CommandGetDbSchemas;
use rsql_driver::{Catalog, Error, Metadata, QueryResultExt, Result, Row, Schema, TypedConnection};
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
        .map_err(|error| Error::io(error.to_string()))?;
    let mut query_result = convert_flight_info_to_query_result(client, flight_info).await?;
    read_catalogs(&mut query_result, metadata).await
}

async fn read_catalogs(
    query_result: &mut impl QueryResultExt,
    metadata: &mut Metadata,
) -> Result<()> {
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
        .map_err(|error| Error::io(error.to_string()))?;
    let mut query_result = convert_flight_info_to_query_result(client, flight_info).await?;
    read_schemas(&mut query_result, metadata).await
}

async fn read_schemas(
    query_result: &mut impl QueryResultExt,
    metadata: &mut Metadata,
) -> Result<()> {
    let mut schema_map = HashMap::<String, Vec<Schema>>::new();
    while let Some(row) = query_result.next().await? {
        let (Ok(catalog_name), Ok(schema_name)) = (row.get_ref(0), row.get_ref(1)) else {
            continue;
        };
        let catalog_name = catalog_name.to_string();
        let schema = Schema::new(schema_name.to_string(), false);
        schema_map.entry(catalog_name).or_default().push(schema);
    }

    let mut entries = schema_map.into_iter().collect::<Vec<_>>();
    entries.sort_by_key(|(catalog, _)| catalog.to_ascii_lowercase());
    let mut current = true;
    for (catalog_name, mut schemas) in entries {
        let Some(catalog) = metadata.get_mut(&catalog_name) else {
            continue;
        };
        catalog.set_current(current);
        current = false;
        schemas.sort_by_key(|schema| schema.name().to_ascii_lowercase());
        for schema in schemas {
            catalog.add(schema);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{MemoryQueryResult, Value};

    #[tokio::test]
    async fn incomplete_rows_and_unknown_catalogs_are_skipped() -> Result<()> {
        let mut metadata = Metadata::default();
        let name = Value::String("warehouse".to_string());
        let mut catalogs = MemoryQueryResult::new(
            vec!["catalog".to_string()],
            vec![vec![], vec![name.clone()]],
        );
        read_catalogs(&mut catalogs, &mut metadata).await?;
        let mut schemas = MemoryQueryResult::new(
            vec!["catalog".to_string(), "schema".to_string()],
            vec![
                vec![name.clone()],
                vec![
                    Value::String("absent".to_string()),
                    Value::String("unused".to_string()),
                ],
                vec![name, Value::String("reports".to_string())],
            ],
        );
        read_schemas(&mut schemas, &mut metadata).await?;
        assert!(metadata.get("absent").is_none());
        let current = metadata.current_catalog().expect("valid catalog");
        assert_eq!(current.name(), "warehouse");
        assert_eq!(current.schemas().len(), 1);
        Ok(())
    }
}
