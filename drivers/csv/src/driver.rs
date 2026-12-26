use file_type::FileType;
use rsql_driver::{Result, TypedDriver};
use rsql_driver_delimited::Driver as DelimitedDriver;
use rsql_driver_polars::Connection;
use url::Url;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "csv"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let mut parsed_url = Url::parse(url)?;
        parsed_url.query_pairs_mut().append_pair("separator", ",");
        <DelimitedDriver as TypedDriver>::connect(&DelimitedDriver, parsed_url.as_str()).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type.extensions().contains(&"csv")
    }
}

rsql_driver::impl_dyn_driver!(Driver);
