use aws_sdk_dynamodb::Client;
use rsql_driver::{Catalog, Column, Error, Index, Metadata, Result, Schema, Table};

pub(crate) async fn populate_metadata(metadata: &mut Metadata, client: &Client) -> Result<()> {
    let mut schema = Schema::new("dynamodb", true);
    retrieve_tables(client, &mut schema).await?;
    let mut catalog = Catalog::new("default", true);
    catalog.add(schema);
    metadata.add(catalog);
    Ok(())
}

async fn retrieve_tables(client: &Client, schema: &mut Schema) -> Result<()> {
    let tables = client
        .list_tables()
        .send()
        .await
        .map_err(|error| Error::io(format!("{error:?}")))?;
    let table_names = tables.table_names();

    for table_name in table_names {
        let table_description = client
            .describe_table()
            .table_name(table_name)
            .send()
            .await
            .map_err(|error| Error::io(format!("{error:?}")))?;

        if let Some(description) = table_description.table() {
            let mut table = Table::new(table_name);

            for attribute in description.attribute_definitions() {
                let name = attribute.attribute_name.clone();
                let data_type = attribute.attribute_type.to_string();
                let column = Column::new(name, data_type, false, None);
                table.add_column(column);
            }

            for key in description.key_schema() {
                let key_name = key.attribute_name.clone();
                let key_type = key.key_type.to_string();
                let unique = key_type == "HASH";
                let index = Index::new(key_name.clone(), vec![key_name], unique);
                table.add_index(index);
            }

            schema.add(table);
        }
    }
    Ok(())
}
