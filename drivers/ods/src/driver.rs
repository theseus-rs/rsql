use file_type::FileType;
use rsql_driver::{Result, TypedDriver};
use rsql_driver_polars::Connection;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "ods"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        <rsql_driver_excel::Driver as TypedDriver>::connect(&rsql_driver_excel::Driver, url).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type
            .media_types()
            .contains(&"application/vnd.oasis.opendocument.spreadsheet")
    }
}

rsql_driver::impl_dyn_driver!(Driver);
