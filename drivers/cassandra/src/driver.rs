use file_type::FileType;
use rsql_driver::{
    Error, Metadata, Result, Statement, StatementMetadata, TypedConnection, TypedDriver, ValueRef,
    redact_url,
};
use rsql_driver_scylladb::{Connection as ScyllaConnection, ScyllaQueryResult};
use std::sync::Arc;
use url::Url;

/// Driver for Apache Cassandra using native CQL.
#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "cassandra"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        Box::pin(Connection::new(url)).await
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

/// Active Apache Cassandra connection.
pub struct Connection {
    url: String,
    inner: ScyllaConnection,
}

impl Connection {
    /// Connect to Apache Cassandra using an rsql `cassandra://` URL.
    ///
    /// # Errors
    /// Returns an error when the URL is invalid, TLS material cannot be loaded, or the cluster
    /// cannot be reached.
    pub async fn new(url: &str) -> Result<Self> {
        let scylladb_url = translate_url(url)?;
        let inner = Box::pin(ScyllaConnection::new(&scylladb_url)).await?;
        Ok(Self {
            url: url.to_string(),
            inner,
        })
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = ScyllaQueryResult;

    fn url(&self) -> &str {
        &self.url
    }

    async fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        'c: 'p,
    {
        self.inner.execute_refs(sql, params).await
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        self.inner.query_refs(sql, params).await
    }

    async fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> Result<Statement>
    where
        'c: 'p,
    {
        self.inner.prepare(sql).await
    }

    async fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        'c: 'p,
    {
        self.inner.execute_prepared_refs(stmt, params).await
    }

    async fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        self.inner.query_prepared_refs(stmt, params).await
    }

    async fn is_healthy(&mut self) -> bool {
        self.inner.is_healthy().await
    }

    fn close(&mut self) -> impl Future<Output = Result<()>> + Send {
        self.inner.close()
    }

    fn is_dirty(&self) -> bool {
        self.inner.is_dirty()
    }

    fn mark_dirty(&mut self) {
        self.inner.mark_dirty();
    }

    async fn reset(&mut self) -> Result<()> {
        self.inner.reset().await
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        self.inner.metadata().await
    }

    fn parse_sql(&self, sql: &str) -> StatementMetadata {
        self.inner.parse_sql(sql)
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .field("inner", &self.inner)
            .finish()
    }
}

fn translate_url(url: &str) -> Result<String> {
    let parsed = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
    if parsed.scheme() != "cassandra" {
        return Err(Error::invalid_url(format!(
            "expected cassandra URL scheme, found {}",
            parsed.scheme()
        )));
    }
    for (name, _) in parsed.query_pairs() {
        if name == "client_route" {
            return Err(Error::invalid_url(
                "unsupported Cassandra URL option: client_route".to_string(),
            ));
        }
    }
    let suffix = url.split_once(':').map_or("", |(_, rest)| rest);
    Ok(format!("scylladb:{suffix}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::Driver as DynDriverTrait;

    #[test]
    fn test_driver_identifier_and_file_type() {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "cassandra");
        assert_eq!(DynDriverTrait::identifier(&driver), "cassandra");
        assert_eq!(format!("{driver:?}"), "Driver");

        let file_type = FileType::from_bytes(b"plain text");
        assert!(!TypedDriver::supports_file_type(&driver, file_type));
        assert!(!DynDriverTrait::supports_file_type(&driver, file_type));
    }

    #[test]
    fn test_translate_url_valid() -> Result<()> {
        assert_eq!(
            translate_url("cassandra://localhost:9042/my_keyspace")?,
            "scylladb://localhost:9042/my_keyspace"
        );
        assert_eq!(
            translate_url("CASSANDRA://user:pass@node1/ks?node=node2&datacenter=dc1")?,
            "scylladb://user:pass@node1/ks?node=node2&datacenter=dc1"
        );
        assert_eq!(
            translate_url("cassandra://cloud.example/ks?sslmode=verify-full&ssl_ca=ca.pem")?,
            "scylladb://cloud.example/ks?sslmode=verify-full&ssl_ca=ca.pem"
        );
        Ok(())
    }

    #[test]
    fn test_translate_url_invalid() {
        for url in [
            "not a url",
            "scylladb://localhost:9042",
            "http://localhost:9042",
            "cassandra://localhost:9042?client_route=route-a",
        ] {
            assert!(translate_url(url).is_err(), "URL should fail: {url}");
        }
    }

    #[tokio::test]
    async fn test_connect_rejects_invalid_urls() {
        let driver = Driver;
        for url in [
            "not a url",
            "scylladb://localhost:9042",
            "cassandra:///nohost",
            "cassandra://localhost:9042?client_route=route-a",
            "cassandra://localhost:9042?unknown=1",
        ] {
            assert!(
                TypedDriver::connect(&driver, url).await.is_err(),
                "TypedDriver::connect should fail for {url}"
            );
            assert!(
                DynDriverTrait::connect(&driver, url).await.is_err(),
                "DynDriver::connect should fail for {url}"
            );
        }
    }
}
