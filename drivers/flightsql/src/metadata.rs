use crate::driver::{Connection as FlightSqlConnection, convert_flight_info_to_query_result};
use arrow_flight::sql::{CommandGetDbSchemas, CommandGetTables};
use arrow_ipc::reader::StreamReader;
use rsql_driver::{
    Catalog, Column, Error, Metadata, QueryResultExt, Result, Row, Schema, Table, TypedConnection,
    ValueRef, View,
};
use std::collections::HashMap;
use std::io::Cursor;

pub(crate) async fn get_metadata(connection: &mut FlightSqlConnection) -> Result<Metadata> {
    let mut metadata = Metadata::with_dialect(connection.dialect());

    retrieve_catalogs(connection, &mut metadata).await?;
    retrieve_schemas(connection, &mut metadata).await?;
    retrieve_tables(connection, &mut metadata).await?;

    Ok(metadata)
}

fn value_ref_to_optional_name(value: ValueRef<'_>) -> String {
    match value {
        ValueRef::Null => String::new(),
        ValueRef::Str(s) => s.to_string(),
        other => other.to_string(),
    }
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
        let Ok(name_ref) = row.get_ref(0) else {
            continue;
        };
        let name = value_ref_to_optional_name(name_ref);
        let catalog = Catalog::new(name, false);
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
        let (Ok(catalog_ref), Ok(schema_ref)) = (row.get_ref(0), row.get_ref(1)) else {
            continue;
        };
        let catalog_name = value_ref_to_optional_name(catalog_ref);
        let schema_name = value_ref_to_optional_name(schema_ref);
        let schema = Schema::new(schema_name, false);
        schema_map.entry(catalog_name).or_default().push(schema);
    }

    // Single-catalog FlightSQL servers may return empty get_catalogs() and NULL catalog_name rows.
    if metadata.catalogs().len() == 0 {
        let mut inferred: Vec<String> = schema_map.keys().cloned().collect();
        inferred.sort_by_key(|name| name.to_ascii_lowercase());
        for name in inferred {
            metadata.add(Catalog::new(name, false));
        }
    }

    let mut catalogs = schema_map.keys().cloned().collect::<Vec<_>>();
    catalogs.sort_by_key(|name| name.to_ascii_lowercase());

    let first_catalog = catalogs
        .iter()
        .find(|name| metadata.get(name).is_some())
        .cloned();
    for catalog_name in catalogs {
        let Some(catalog) = metadata.get_mut(&catalog_name) else {
            continue;
        };

        let is_current_catalog = first_catalog.as_deref() == Some(catalog.name());
        if is_current_catalog {
            catalog.set_current(true);
        }

        if let Some(mut schemas) = schema_map.remove(catalog.name()) {
            schemas.sort_by_key(|schema| schema.name().to_ascii_lowercase());
            for (idx, mut schema) in schemas.into_iter().enumerate() {
                if is_current_catalog && idx == 0 {
                    schema.set_current(true);
                }
                catalog.add(schema);
            }
        }
    }

    Ok(())
}

async fn retrieve_tables(
    connection: &mut FlightSqlConnection,
    metadata: &mut Metadata,
) -> Result<()> {
    let client = connection.client_mut();
    let request = CommandGetTables {
        catalog: None,
        db_schema_filter_pattern: None,
        table_name_filter_pattern: None,
        table_types: Vec::new(),
        include_schema: true,
    };
    let flight_info = match client.get_tables(request).await {
        Ok(info) => info,
        Err(error) => {
            let msg = error.to_string();
            let lower = msg.to_ascii_lowercase();
            if lower.contains("unimplemented") || lower.contains("not implemented") {
                return Ok(());
            }
            return Err(Error::io(msg));
        }
    };
    let mut query_result = convert_flight_info_to_query_result(client, flight_info).await?;

    while let Some(row) = query_result.next().await? {
        let (Ok(catalog_ref), Ok(schema_ref), Ok(table_ref), Ok(type_ref)) = (
            row.get_ref(0),
            row.get_ref(1),
            row.get_ref(2),
            row.get_ref(3),
        ) else {
            continue;
        };
        let catalog_name = value_ref_to_optional_name(catalog_ref);
        let schema_name = value_ref_to_optional_name(schema_ref);
        let table_name = value_ref_to_optional_name(table_ref);
        let table_type = value_ref_to_optional_name(type_ref);

        let columns = match row.get_ref(4) {
            Ok(ValueRef::Bytes(schema_bytes)) if !schema_bytes.is_empty() => {
                decode_ipc_columns(schema_bytes)
            }
            _ => Vec::new(),
        };

        let Some(schema) = metadata
            .get_mut(&catalog_name)
            .and_then(|c| c.get_mut(&schema_name))
        else {
            continue;
        };

        let upper_type = table_type.to_ascii_uppercase();
        if upper_type.contains("VIEW") {
            let mut view = View::new(table_name);
            for col in columns {
                view.add_column(col);
            }
            schema.add_view(view);
        } else {
            let mut table = Table::new(table_name);
            for col in columns {
                table.add_column(col);
            }
            schema.add(table);
        }
    }

    Ok(())
}

fn decode_ipc_columns(schema_bytes: &[u8]) -> Vec<Column> {
    let Ok(reader) = StreamReader::try_new(Cursor::new(schema_bytes), None) else {
        return Vec::new();
    };
    reader
        .schema()
        .fields()
        .iter()
        .map(|field| {
            Column::new(
                field.name().as_str(),
                &field.data_type().to_string(),
                !field.is_nullable(),
                None::<&str>,
            )
        })
        .collect()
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
