use file_type::FileType;
use rsql_driver::{BoxFuture, Connection, Result};

#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "http"
    }

    fn connect<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Connection>>> {
        Box::pin(async move {
            let driver = rsql_driver_https::Driver;
            driver.connect(url).await
        })
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        let driver = rsql_driver_https::Driver;
        driver.supports_file_type(file_type)
    }
}
