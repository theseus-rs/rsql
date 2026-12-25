use rsql_driver::{Result, TypedDriver};

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = rsql_driver_postgresql::Connection;

    fn identifier(&self) -> &'static str {
        "cockroachdb"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        rsql_driver_postgresql::Driver.connect(url).await
    }
}

rsql_driver::impl_dyn_driver!(Driver);
