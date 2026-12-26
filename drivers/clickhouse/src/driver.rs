use crate::connection::Connection;
use file_type::FileType;
use rsql_driver::{Result, TypedDriver};
use std::future::{Future, ready};

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "clickhouse"
    }

    fn connect(&self, url: &str) -> impl Future<Output = Result<Self::Connection>> + Send {
        ready(Connection::new(url))
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{Driver as DynDriver, TypedConnection};

    #[tokio::test]
    async fn test_driver_trait_methods() -> Result<()> {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "clickhouse");
        assert_eq!(DynDriver::identifier(&driver), "clickhouse");
        assert!(format!("{driver:?}").contains("Driver"));

        let file_type = FileType::from_bytes(b"plain text");
        assert!(!TypedDriver::supports_file_type(&driver, file_type));
        assert!(!DynDriver::supports_file_type(&driver, file_type));

        let url = "clickhouse://localhost:8123/default?scheme=http";
        let conn = TypedDriver::connect(&driver, url).await?;
        assert_eq!(conn.url(), url);

        let dyn_conn = DynDriver::connect(&driver, url).await?;
        assert_eq!(dyn_conn.url(), url);

        assert!(TypedDriver::connect(&driver, "not a url").await.is_err());
        assert!(DynDriver::connect(&driver, "not a url").await.is_err());
        Ok(())
    }
}
