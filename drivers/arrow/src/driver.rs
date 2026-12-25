use file_type::FileType;
use polars::io::HiveOptions;
use polars::io::ipc::IpcScanOptions;
use polars::prelude::{LazyFrame, PlRefPath, UnifiedScanArgs};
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
        "arrow"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();

        // Verify file exists and is readable eagerly in connect().
        let _file = File::open(&file_name)?;

        let scan_args = UnifiedScanArgs {
            cache: false,
            glob: false,
            hive_options: HiveOptions::new_disabled(),
            rechunk: false,
            ..UnifiedScanArgs::default()
        };
        let lazy_frame = LazyFrame::scan_ipc(
            PlRefPath::new(file_name.as_str()),
            IpcScanOptions::default(),
            scan_args,
        )
        .map_err(|error| IoError(error.to_string()))?;

        let table_name = rsql_driver_polars::get_table_name(file_name)?;
        let context = SQLContext::new();
        context.register(table_name.as_str(), lazy_frame);

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type
            .media_types()
            .contains(&"application/vnd.apache.arrow.file")
    }
}

rsql_driver::impl_dyn_driver!(Driver);
