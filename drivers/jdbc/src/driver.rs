use rsql_driver::{Result, TypedDriver, impl_dyn_driver};

#[derive(Clone, Copy, Debug, Default)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = crate::Connection;

    fn identifier(&self) -> &'static str {
        "jdbc"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        crate::Connection::new(url, crate::Options::parse(url)?).await
    }
}

impl_dyn_driver!(Driver);

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::FileType;

    #[test]
    fn identifier_and_file_type() {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "jdbc");
        assert_eq!(rsql_driver::Driver::identifier(&driver), "jdbc");
        assert!(!rsql_driver::Driver::supports_file_type(
            &driver,
            FileType::from_bytes(b"SQLite format 3\0"),
        ));
    }
}
