use file_type::FileType;
use polars::io::SerReader;
use polars::prelude::{IntoLazy, JsonReader};
use polars_sql::SQLContext;
use rsql_driver::Error::{ConversionError, IoError};
use rsql_driver::{Result, TypedDriver, UrlExtension};
use rsql_driver_polars::Connection;
use std::collections::HashMap;
use std::fs::File;
use std::num::NonZeroUsize;
use url::Url;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "json"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let query_parameters: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();

        // Read Options
        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
        let ignore_errors = query_parameters
            .get("ignore_errors")
            .is_some_and(|value| value == "true");
        let infer_schema_length = match query_parameters.get("infer_schema_length") {
            Some(infer_schema_length) => {
                let length = infer_schema_length
                    .parse::<usize>()
                    .map_err(|error| ConversionError(error.to_string()))?;
                if length == 0 {
                    None
                } else {
                    NonZeroUsize::new(length)
                }
            }
            None => NonZeroUsize::new(100),
        };
        let table_name = rsql_driver_polars::get_table_name(&file_name)?;

        #[cfg(not(target_family = "wasm"))]
        let data_frame = tokio::task::spawn_blocking(move || {
            read_json(&file_name, infer_schema_length, ignore_errors)
        })
        .await
        .map_err(|error| IoError(error.to_string()))??;
        #[cfg(target_family = "wasm")]
        let data_frame = read_json(&file_name, infer_schema_length, ignore_errors)?;

        let context = SQLContext::new();
        context.register(table_name.as_str(), data_frame.lazy());

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type.media_types().contains(&"application/json")
    }
}

fn read_json(
    file_name: &str,
    infer_schema_length: Option<NonZeroUsize>,
    ignore_errors: bool,
) -> Result<polars::frame::DataFrame> {
    let file = File::open(file_name)?;
    JsonReader::new(file)
        .infer_schema_len(infer_schema_length)
        .with_ignore_errors(ignore_errors)
        .finish()
        .map_err(|error| IoError(error.to_string()))
}

rsql_driver::impl_dyn_driver!(Driver);

#[cfg(test)]
mod test {
    use super::*;
    use rsql_driver::{ConnectionExt, Driver as DynDriver, QueryResultExt, Value};
    use rsql_driver_test_utils::dataset_url;

    fn database_url() -> String {
        dataset_url("json", "users.json")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_driver_connect() -> Result<()> {
        let database_url = database_url();
        let driver = Driver;
        let mut connection = DynDriver::connect(&driver, &database_url).await?;
        assert_eq!(database_url, connection.url());
        connection.close().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_connection_interface() -> Result<()> {
        let database_url = database_url();
        let driver = Driver;
        let mut connection = DynDriver::connect(&driver, &database_url).await?;

        let mut query_result = connection
            .query("SELECT id, name FROM users ORDER BY id", &[])
            .await?;

        let columns: Vec<&str> = query_result.schema().column_names().collect();
        assert_eq!(columns, vec!["id", "name"]);
        assert_eq!(
            query_result
                .next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::I64(1), Value::String("John Doe".to_string())])
        );
        assert_eq!(
            query_result
                .next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::I64(2), Value::String("Jane Smith".to_string())])
        );
        assert!(query_result.next().await?.is_none());
        drop(query_result);

        connection.close().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_json_connect_options() {
        let base = database_url();
        let driver = Driver;
        assert!(
            DynDriver::connect(&driver, &format!("{base}?infer_schema_length=0"))
                .await
                .is_ok()
        );
        assert!(
            DynDriver::connect(&driver, &format!("{base}?infer_schema_length=50"))
                .await
                .is_ok()
        );
        assert!(
            DynDriver::connect(&driver, &format!("{base}?ignore_errors=true"))
                .await
                .is_err()
        );
        assert!(
            DynDriver::connect(&driver, &format!("{base}?infer_schema_length=bad"))
                .await
                .is_err()
        );
    }
}
