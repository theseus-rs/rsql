use crate::error::{Error, Result};
use crate::{CachedMetadataConnection, Connection, Driver};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::sync::{Arc, LazyLock, RwLock};
use tracing::instrument;
use url::Url;

#[cfg(feature = "file-type")]
use file_type::FileType;

type DriverMap = BTreeMap<&'static str, Arc<dyn Driver>>;

static DRIVERS: LazyLock<RwLock<DriverMap>> = LazyLock::new(|| RwLock::new(BTreeMap::new()));

/// Manages available drivers registered by URL scheme.
#[derive(Debug)]
pub struct DriverManager;

impl DriverManager {
    /// Add a new driver to the list of available drivers.
    ///
    /// # Errors
    /// * If a lock for drivers cannot be acquired
    pub fn add(driver: Arc<dyn Driver>) -> Result<()> {
        let identifier = driver.identifier();
        let _ = DRIVERS
            .write()
            .map_err(|error| Error::io(error.to_string()))?
            .insert(identifier, driver);
        Ok(())
    }

    /// Get a driver by scheme identifier.
    ///
    /// # Errors
    /// * If a lock for drivers cannot be acquired
    pub fn get<S: AsRef<str>>(identifier: S) -> Result<Option<Arc<dyn Driver>>> {
        let identifier = identifier.as_ref();
        let driver = DRIVERS
            .read()
            .map_err(|error| Error::io(error.to_string()))?
            .get(identifier)
            .map(Arc::clone);
        Ok(driver)
    }

    /// Get a driver by file type.
    ///
    /// # Errors
    /// * If a lock for drivers cannot be acquired
    #[cfg(feature = "file-type")]
    pub fn get_by_file_type(file_type: &FileType) -> Result<Option<Arc<dyn Driver>>> {
        let driver = DRIVERS
            .read()
            .map_err(|error| Error::io(error.to_string()))?
            .values()
            .find(|driver| driver.supports_file_type(file_type))
            .map(Arc::clone);
        Ok(driver)
    }

    /// Get all registered drivers.
    ///
    /// # Errors
    /// * If a lock for drivers cannot be acquired
    pub fn drivers() -> Result<Vec<Arc<dyn Driver>>> {
        let drivers = DRIVERS
            .read()
            .map_err(|error| Error::io(error.to_string()))?;
        Ok(drivers.values().cloned().collect())
    }

    /// Connect directly to a data source using the specified URL without metadata-cache wrapping.
    ///
    /// For interactive CLI/REPL workloads that benefit from cached metadata and key inference,
    /// wrap the connection in [`CachedMetadataConnection`] or call
    /// [`DriverManager::connect_with_metadata_cache`].
    ///
    /// # Errors
    /// * [`ErrorKind::InvalidUrl`](crate::ErrorKind::InvalidUrl) if `url` cannot be parsed as a valid URL
    /// * [`ErrorKind::DriverNotFound`](crate::ErrorKind::DriverNotFound) if no driver is registered for the URL scheme
    /// * [`ErrorKind::IoError`](crate::ErrorKind::IoError) if a lock for drivers cannot be acquired
    /// * Any error returned by the underlying driver when establishing the connection
    #[instrument(name = "connect", level = "info", skip(url))]
    pub async fn connect<S: AsRef<str>>(url: S) -> Result<Box<dyn Connection>> {
        let url = url.as_ref();
        let parsed_url = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        let scheme = parsed_url.scheme();

        match Self::get(scheme)? {
            Some(driver) => driver.connect(url).await,
            None => Err(Error::driver_not_found(scheme)),
        }
    }

    /// Connect and wrap the returned connection in an opt-in [`CachedMetadataConnection`].
    ///
    /// # Errors
    /// Same as [`DriverManager::connect`].
    pub async fn connect_with_metadata_cache<S: AsRef<str>>(url: S) -> Result<Box<dyn Connection>> {
        let connection = Self::connect(url).await?;
        Ok(Box::new(CachedMetadataConnection::new(connection)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MockConnection, MockDriver};

    const IDENTIFIER: &str = "test";

    fn add_mock_driver() -> Result<()> {
        let mut mock_driver = MockDriver::new();
        mock_driver.expect_identifier().returning(|| IDENTIFIER);
        #[cfg(feature = "file-type")]
        mock_driver.expect_supports_file_type().returning(|_| false);
        mock_driver
            .expect_connect()
            .returning(|_| Ok(Box::new(MockConnection::new())));
        DriverManager::add(Arc::new(mock_driver))?;
        Ok(())
    }

    #[test]
    fn test_add() -> Result<()> {
        add_mock_driver()?;
        let result = DriverManager::get(IDENTIFIER)?;
        assert!(result.is_some());
        Ok(())
    }

    #[tokio::test]
    async fn test_connect_with_colon() -> Result<()> {
        add_mock_driver()?;
        let _ = DriverManager::connect(format!("{IDENTIFIER}:").as_str()).await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_connect_without_colon() -> Result<()> {
        add_mock_driver()?;
        let result = DriverManager::connect(IDENTIFIER).await;
        assert!(result.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_connect_error() {
        let result = DriverManager::connect("foo").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_drivers_missing_scheme_and_metadata_cache() -> Result<()> {
        add_mock_driver()?;
        let drivers = DriverManager::drivers()?;
        assert!(!drivers.is_empty());

        assert!(DriverManager::get("nonexistent-scheme")?.is_none());

        let err = DriverManager::connect("nonexistent-scheme://db")
            .await
            .expect_err("expected DriverNotFound");
        assert!(matches!(err.kind(), crate::ErrorKind::DriverNotFound(_)));

        let mut cached =
            DriverManager::connect_with_metadata_cache(format!("{IDENTIFIER}:")).await?;
        let _meta = cached.metadata().await?;
        Ok(())
    }

    #[cfg(feature = "file-type")]
    #[test]
    fn test_get_by_file_type() -> Result<()> {
        let target_ft = FileType::from_bytes(b"SQLite format 3\0");
        let target_name = target_ft.name();
        let mut mock_driver = MockDriver::new();
        mock_driver.expect_identifier().returning(|| "ft_test");
        mock_driver
            .expect_supports_file_type()
            .returning(move |ft| ft.name() == target_name);
        DriverManager::add(Arc::new(mock_driver))?;

        let found = DriverManager::get_by_file_type(target_ft)?;
        assert!(found.is_some());

        let other_ft = FileType::from_bytes(b"plain text");
        let not_found = DriverManager::get_by_file_type(other_ft)?;
        assert!(not_found.is_none());
        Ok(())
    }
}
