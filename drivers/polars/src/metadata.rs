use crate::Connection as PolarsConnection;
use polars::datatypes::{DataType, Field};
use polars::prelude::SchemaExt;
use polars_sql::SQLContext;
use rsql_driver::Error::IoError;
use rsql_driver::{Catalog, Column, Metadata, Result, Schema, Table};
use std::sync::Arc;
use tokio::sync::Mutex;

pub(crate) async fn get_metadata(connection: &PolarsConnection) -> Result<Arc<Metadata>> {
    let context = connection.context();

    #[cfg(not(target_family = "wasm"))]
    let metadata = tokio::task::spawn_blocking(move || build_metadata_blocking(&context))
        .await
        .map_err(|error| IoError(error.to_string()))??;

    #[cfg(target_family = "wasm")]
    let metadata = build_metadata_async(&context).await?;

    Ok(Arc::new(metadata))
}

#[cfg(not(target_family = "wasm"))]
fn build_metadata_blocking(context: &Arc<Mutex<SQLContext>>) -> Result<Metadata> {
    let lazy_frames = {
        let mut guard = context.blocking_lock();
        extract_table_frames(&mut guard)?
    };
    build_metadata_from_frames(lazy_frames)
}

#[cfg(target_family = "wasm")]
async fn build_metadata_async(context: &Arc<Mutex<SQLContext>>) -> Result<Metadata> {
    let lazy_frames = {
        let mut guard = context.lock().await;
        extract_table_frames(&mut guard)?
    };
    build_metadata_from_frames(lazy_frames)
}

fn extract_table_frames(
    context: &mut SQLContext,
) -> Result<Vec<(String, polars::prelude::LazyFrame)>> {
    let table_names = context.get_tables();
    let mut frames = Vec::with_capacity(table_names.len());
    for table_name in table_names {
        let safe_table_name = table_name.replace('"', "\"\"");
        let lazy_frame = context
            .execute(&format!("SELECT * FROM \"{safe_table_name}\""))
            .map_err(|error| IoError(error.to_string()))?;
        frames.push((table_name, lazy_frame));
    }
    Ok(frames)
}

fn build_metadata_from_frames(
    lazy_frames: Vec<(String, polars::prelude::LazyFrame)>,
) -> Result<Metadata> {
    let mut schema = Schema::new("polars", true);
    for (table_name, mut lazy_frame) in lazy_frames {
        let data_frame_schema = lazy_frame
            .collect_schema()
            .map_err(|error| IoError(error.to_string()))?;

        let mut table = Table::new(&table_name);
        for field in data_frame_schema.iter_fields() {
            add_table_column(&mut table, "", &field);
        }
        schema.add(table);
    }

    let mut catalog = Catalog::new("default", true);
    catalog.add(schema);

    let mut metadata = Metadata::default();
    metadata.add(catalog);
    Ok(metadata)
}

fn add_table_column(table: &mut Table, column_prefix: &str, field: &Field) {
    let column_name = if column_prefix.is_empty() {
        field.name().to_string()
    } else {
        format!("{column_prefix}.{}", field.name())
    };
    let data_type = field.dtype();
    let column_type = data_type.to_string();
    let column = Column::new(column_name.clone(), column_type, false, None);
    table.add_column(column);

    match data_type {
        DataType::List(inner_data_type) => {
            if let DataType::Struct(fields) = inner_data_type.as_ref() {
                let column_prefix = format!("{column_name}[]");
                for field in fields {
                    add_table_column(table, &column_prefix, field);
                }
            }
        }
        DataType::Struct(fields) => {
            for field in fields {
                add_table_column(table, &column_name, field);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use polars::prelude::{DataFrame, IntoLazy, NamedFrom, Series};
    use polars_sql::SQLContext;
    use rsql_driver::TypedConnection;

    #[tokio::test(flavor = "multi_thread")]
    async fn test_metadata() -> Result<()> {
        let ids = Series::new("id".into(), &[1i64, 2i64]);
        let names = Series::new("name".into(), &["John Doe", "Jane Smith"]);
        let data_frame = DataFrame::new_infer_height(vec![
            polars::prelude::Column::from(ids),
            polars::prelude::Column::from(names),
        ])
        .map_err(|error| IoError(error.to_string()))?;
        let context = SQLContext::new();
        context.register("users", data_frame.lazy());
        let mut connection = PolarsConnection::new("polars://", context).await?;

        let metadata = connection.metadata().await?;
        assert_eq!(metadata.catalogs().len(), 1);
        let catalog = metadata.current_catalog().expect("catalog");
        assert_eq!(catalog.schemas().len(), 1);
        let schema = catalog.current_schema().expect("schema");
        assert_eq!(schema.tables().len(), 1);

        let users_table = schema.get("users").expect("users table");
        assert_eq!(users_table.name(), "users");
        assert_eq!(users_table.columns().len(), 2);
        let id_column = users_table.get_column("id").expect("id column");
        assert_eq!(id_column.name(), "id");
        assert_eq!(id_column.data_type(), "i64");
        assert!(!id_column.not_null());
        assert_eq!(id_column.default(), None);
        let name_column = users_table.get_column("name").expect("name column");
        assert_eq!(name_column.name(), "name");
        assert_eq!(name_column.data_type(), "str");
        assert!(!name_column.not_null());
        assert_eq!(name_column.default(), None);

        assert_eq!(users_table.indexes().len(), 0);

        connection.close().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_metadata_nested_struct_and_list_struct() {
        use polars::prelude::{IntoSeries, StructChunked};

        let f1 = Series::new("city".into(), &["NYC"]);
        let f2 = Series::new("zip".into(), &[10_001i32]);
        let addr = StructChunked::from_series("address".into(), 1, [f1, f2].iter())
            .expect("address struct")
            .into_series();

        let item_id = Series::new("sku".into(), &["A1", "B2"]);
        let item_struct = StructChunked::from_series("".into(), 2, [item_id].iter())
            .expect("item struct")
            .into_series();
        let items = Series::new("items".into(), &[item_struct]);
        let tags = Series::new("tags".into(), &[Series::new("".into(), &[1i32, 2])]);

        let data_frame = DataFrame::new_infer_height(vec![
            polars::prelude::Column::from(addr),
            polars::prelude::Column::from(items),
            polars::prelude::Column::from(tags),
        ])
        .expect("orders df");
        let context = SQLContext::new();
        context.register("orders", data_frame.lazy());
        let mut connection = PolarsConnection::new("polars://", context)
            .await
            .expect("connect");

        let metadata = connection.metadata().await.expect("metadata");
        let table = metadata
            .current_catalog()
            .expect("catalog")
            .current_schema()
            .expect("schema")
            .get("orders")
            .expect("orders");
        assert!(table.get_column("address").is_some());
        assert!(table.get_column("address.city").is_some());
        assert!(table.get_column("address.zip").is_some());
        assert!(table.get_column("items").is_some());
        assert!(table.get_column("items[].sku").is_some());
        assert!(table.get_column("tags").is_some());

        connection.close().await.expect("close");
    }
}
