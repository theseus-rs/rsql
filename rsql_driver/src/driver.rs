use crate::connection::{BoxFuture, Connection, DynConnection, TypedConnection};
use crate::error::{Error, Result};
use std::fmt::Debug;
use std::future::Future;

#[cfg(feature = "file-type")]
use file_type::FileType;

/// Zero-boxing generic driver trait for high-performance static service usage and [`Pool`](crate::Pool).
pub trait TypedDriver: Debug + Send + Sync {
    /// Concrete connection type produced by this driver.
    type Connection: TypedConnection + 'static;

    /// Returns the URL scheme identifier of the driver (e.g. `"postgres"`, `"rusqlite"`).
    fn identifier(&self) -> &'static str;

    /// Connects to the data source using the specified URL.
    fn connect(&self, url: &str) -> impl Future<Output = Result<Self::Connection>> + Send;

    /// Returns whether the driver supports the specified file type.
    #[cfg(feature = "file-type")]
    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

/// Dyn-compatible driver trait used by [`DriverManager`](crate::DriverManager) and dynamic
/// transport/compression wrappers.
pub trait Driver: Debug + Send + Sync {
    /// Returns the identifier (URL scheme) of the driver.
    fn identifier(&self) -> &'static str;

    /// Connects to the data source using the specified URL.
    fn connect<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Connection>>>;

    /// Returns whether the driver supports the specified file type.
    #[cfg(feature = "file-type")]
    fn supports_file_type(&self, file_type: &FileType) -> bool;
}

/// Wrapper adapting any [`TypedDriver`] into a dyn-compatible [`Driver`].
#[derive(Clone, Copy, Debug)]
pub struct DynDriver<D>(pub D);

impl<D: TypedDriver> Driver for DynDriver<D> {
    fn identifier(&self) -> &'static str {
        self.0.identifier()
    }

    fn connect<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Connection>>> {
        Box::pin(async move {
            let conn = self.0.connect(url).await?;
            Ok(Box::new(DynConnection::new(conn)) as Box<dyn Connection>)
        })
    }

    #[cfg(feature = "file-type")]
    fn supports_file_type(&self, file_type: &FileType) -> bool {
        self.0.supports_file_type(file_type)
    }
}

/// Implements the dyn [`Driver`] trait for a type that already implements [`TypedDriver`].
#[cfg(feature = "file-type")]
#[macro_export]
macro_rules! impl_dyn_driver {
    ($driver:ty) => {
        impl $crate::Driver for $driver {
            fn identifier(&self) -> &'static str {
                <Self as $crate::TypedDriver>::identifier(self)
            }

            fn connect<'a>(
                &'a self,
                url: &'a str,
            ) -> $crate::BoxFuture<'a, $crate::Result<Box<dyn $crate::Connection>>> {
                Box::pin(async move {
                    let conn = <Self as $crate::TypedDriver>::connect(self, url).await?;
                    Ok(Box::new($crate::DynConnection::new(conn)) as Box<dyn $crate::Connection>)
                })
            }

            fn supports_file_type(&self, file_type: &$crate::FileType) -> bool {
                <Self as $crate::TypedDriver>::supports_file_type(self, file_type)
            }
        }
    };
}

/// Implements the dyn [`Driver`] trait for a type that already implements [`TypedDriver`].
#[cfg(not(feature = "file-type"))]
#[macro_export]
macro_rules! impl_dyn_driver {
    ($driver:ty) => {
        impl $crate::Driver for $driver {
            fn identifier(&self) -> &'static str {
                <Self as $crate::TypedDriver>::identifier(self)
            }

            fn connect<'a>(
                &'a self,
                url: &'a str,
            ) -> $crate::BoxFuture<'a, $crate::Result<Box<dyn $crate::Connection>>> {
                Box::pin(async move {
                    let conn = <Self as $crate::TypedDriver>::connect(self, url).await?;
                    Ok(Box::new($crate::DynConnection::new(conn)) as Box<dyn $crate::Connection>)
                })
            }
        }
    };
}

type MockIdentifierFn = Box<dyn Fn() -> &'static str + Send + Sync>;
type MockConnectFn = Box<dyn Fn(&str) -> Result<Box<dyn Connection>> + Send + Sync>;
#[cfg(feature = "file-type")]
type MockFileTypeFn = Box<dyn Fn(&FileType) -> bool + Send + Sync>;

/// Lightweight, zero-dependency mock implementation of [`Driver`] for unit tests.
pub struct MockDriver {
    identifier: Option<MockIdentifierFn>,
    connect: Option<MockConnectFn>,
    #[cfg(feature = "file-type")]
    supports_file_type: Option<MockFileTypeFn>,
}

impl Debug for MockDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockDriver").finish()
    }
}

/// Expectation builder for [`MockDriver::expect_identifier`].
#[derive(Debug)]
pub struct MockDriverIdentifierExpectation<'a> {
    mock: &'a mut MockDriver,
}

impl MockDriverIdentifierExpectation<'_> {
    /// Sets the closure returning the driver identifier.
    pub fn returning<F>(self, f: F)
    where
        F: Fn() -> &'static str + Send + Sync + 'static,
    {
        self.mock.identifier = Some(Box::new(f));
    }
}

/// Expectation builder for [`MockDriver::expect_connect`].
#[derive(Debug)]
pub struct MockDriverConnectExpectation<'a> {
    mock: &'a mut MockDriver,
}

impl MockDriverConnectExpectation<'_> {
    /// Sets the closure returning a connection for a URL.
    pub fn returning<F>(self, f: F)
    where
        F: Fn(&str) -> Result<Box<dyn Connection>> + Send + Sync + 'static,
    {
        self.mock.connect = Some(Box::new(f));
    }
}

/// Expectation builder for [`MockDriver::expect_supports_file_type`].
#[cfg(feature = "file-type")]
#[derive(Debug)]
pub struct MockDriverFileTypeExpectation<'a> {
    mock: &'a mut MockDriver,
}

#[cfg(feature = "file-type")]
impl MockDriverFileTypeExpectation<'_> {
    /// Sets the closure determining file type support.
    pub fn returning<F>(self, f: F)
    where
        F: Fn(&FileType) -> bool + Send + Sync + 'static,
    {
        self.mock.supports_file_type = Some(Box::new(f));
    }
}

impl MockDriver {
    /// Creates a new [`MockDriver`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            identifier: None,
            connect: None,
            #[cfg(feature = "file-type")]
            supports_file_type: None,
        }
    }

    /// Sets an expectation for [`Driver::identifier`].
    pub const fn expect_identifier(&mut self) -> MockDriverIdentifierExpectation<'_> {
        MockDriverIdentifierExpectation { mock: self }
    }

    /// Sets an expectation for [`Driver::connect`].
    pub const fn expect_connect(&mut self) -> MockDriverConnectExpectation<'_> {
        MockDriverConnectExpectation { mock: self }
    }

    /// Sets an expectation for [`Driver::supports_file_type`].
    #[cfg(feature = "file-type")]
    pub const fn expect_supports_file_type(&mut self) -> MockDriverFileTypeExpectation<'_> {
        MockDriverFileTypeExpectation { mock: self }
    }
}

impl Default for MockDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl Driver for MockDriver {
    fn identifier(&self) -> &'static str {
        self.identifier.as_ref().map_or("mock", |f| f())
    }

    fn connect<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Connection>>> {
        let res = self.connect.as_ref().map_or_else(
            || {
                Err(Error::Connection(
                    "MockDriver: connect expectation not set".to_string(),
                ))
            },
            |f| f(url),
        );
        Box::pin(async move { res })
    }

    #[cfg(feature = "file-type")]
    fn supports_file_type(&self, file_type: &FileType) -> bool {
        self.supports_file_type
            .as_ref()
            .is_some_and(|f| f(file_type))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::MockConnection;
    use crate::result::MemoryQueryResult;
    use crate::value::ValueRef;

    #[derive(Debug)]
    struct DummyTypedConn {
        url: String,
    }

    impl TypedConnection for DummyTypedConn {
        type QueryResult<'c> = MemoryQueryResult;

        fn url(&self) -> &str {
            &self.url
        }

        fn execute_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [ValueRef<'p>],
        ) -> impl Future<Output = Result<u64>> + Send
        where
            'c: 'p,
        {
            std::future::ready(Ok(0))
        }

        fn query_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [ValueRef<'p>],
        ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
        where
            'c: 'p,
        {
            std::future::ready(Ok(MemoryQueryResult::default()))
        }
    }

    #[derive(Clone, Copy, Debug)]
    struct DummyTypedDriver;

    impl TypedDriver for DummyTypedDriver {
        type Connection = DummyTypedConn;

        fn identifier(&self) -> &'static str {
            "dummy"
        }

        fn connect(&self, url: &str) -> impl Future<Output = Result<Self::Connection>> + Send {
            let url = url.to_string();
            std::future::ready(Ok(DummyTypedConn { url }))
        }
    }

    impl_dyn_driver!(DummyTypedDriver);

    #[tokio::test]
    async fn test_dyn_driver_and_impl_macro() -> Result<()> {
        use crate::connection::ConnectionExt;

        let dyn_driver = DynDriver(DummyTypedDriver);
        assert_eq!(dyn_driver.identifier(), "dummy");
        let mut conn = dyn_driver.connect("dummy://host").await?;
        assert_eq!(conn.url(), "dummy://host");
        assert_eq!(conn.execute("SELECT 1", &[]).await?, 0);
        let _ = conn.query("SELECT 1", &[]).await?;

        let direct: &dyn Driver = &DummyTypedDriver;
        assert_eq!(direct.identifier(), "dummy");
        let conn2 = direct.connect("dummy://other").await?;
        assert_eq!(conn2.url(), "dummy://other");

        #[cfg(feature = "file-type")]
        let ft = FileType::from_bytes(b"plain text");
        #[cfg(feature = "file-type")]
        assert!(!dyn_driver.supports_file_type(ft));
        #[cfg(feature = "file-type")]
        assert!(!direct.supports_file_type(ft));
        Ok(())
    }

    #[tokio::test]
    async fn test_mock_driver_defaults_and_expectations() -> Result<()> {
        let default_driver = MockDriver::default();
        assert_eq!(format!("{default_driver:?}"), "MockDriver");
        assert_eq!(default_driver.identifier(), "mock");
        let err = default_driver
            .connect("mock://")
            .await
            .expect_err("unset connect should error");
        assert!(matches!(err, Error::Connection(_)));
        #[cfg(feature = "file-type")]
        assert!(!default_driver.supports_file_type(FileType::from_bytes(b"plain text")));

        let mut configured = MockDriver::new();
        configured.expect_identifier().returning(|| "custom");
        configured
            .expect_connect()
            .returning(|_| Ok(Box::new(MockConnection::new())));
        #[cfg(feature = "file-type")]
        configured.expect_supports_file_type().returning(|_| true);

        assert_eq!(configured.identifier(), "custom");
        let _conn = configured.connect("custom://db").await?;
        #[cfg(feature = "file-type")]
        assert!(configured.supports_file_type(FileType::from_bytes(b"plain text")));
        Ok(())
    }
}
