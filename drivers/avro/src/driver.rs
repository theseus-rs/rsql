use file_type::FileType;
use polars::io::SerReader;
use polars::io::avro::AvroReader;
use polars::prelude::IntoLazy;
use polars_sql::SQLContext;
use rsql_driver::Error::IoError;
use rsql_driver::{Result, TypedDriver, UrlExtension};
use rsql_driver_polars::Connection;
use std::fs::File;
use url::Url;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "avro"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
        let table_name = rsql_driver_polars::get_table_name(&file_name)?;

        #[cfg(not(target_family = "wasm"))]
        let data_frame = tokio::task::spawn_blocking(move || read_avro(&file_name))
            .await
            .map_err(|error| IoError(error.to_string()))??;
        #[cfg(target_family = "wasm")]
        let data_frame = read_avro(&file_name)?;

        let context = SQLContext::new();
        context.register(table_name.as_str(), data_frame.lazy());

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type.extensions().contains(&"avro")
    }
}

fn read_avro(file_name: &str) -> Result<polars::frame::DataFrame> {
    let file = File::open(file_name)?;
    AvroReader::new(file)
        .finish()
        .map_err(|error| IoError(error.to_string()))
}

rsql_driver::impl_dyn_driver!(Driver);
