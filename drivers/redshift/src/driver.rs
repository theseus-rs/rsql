use rsql_driver::{
    BoxFuture, DynConnectionRef, Error, Metadata, Result, Statement, StatementMetadata,
    Transaction, TypedConnection, TypedDriver, ValueRef, percent_decode, redact_url,
};
use rsql_driver_postgresql::{
    Connection as PgConnection, PostgreSqlQueryResult, PostgreSqlTransaction,
};
use sqlparser::ast::Statement as SqlStatement;
use sqlparser::dialect::{Dialect, RedshiftSqlDialect};
use std::fmt;
use std::sync::Arc;
use url::Url;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "redshift"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        let password = parsed_url
            .password()
            .map(|pw| percent_decode(pw).into_owned());
        Connection::new(url, password).await
    }
}

rsql_driver::impl_dyn_driver!(Driver);

pub struct Connection {
    url: String,
    inner: PgConnection,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .field("inner", &self.inner)
            .finish()
    }
}

impl Connection {
    /// Creates a new connection to the `Redshift` database.
    ///
    /// # Errors
    /// Returns an error if the connection to the database fails.
    pub async fn new(url: &str, password: Option<String>) -> Result<Self> {
        let inner = PgConnection::new(url, password).await?;
        Ok(Self {
            url: url.to_string(),
            inner,
        })
    }
    /// Starts a zero-boxing driver-native [`PostgreSqlTransaction`].
    ///
    /// # Errors
    /// Returns an error if starting the transaction fails.
    pub async fn begin_transaction(&mut self) -> Result<PostgreSqlTransaction<'_>> {
        self.inner.begin_transaction().await
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = PostgreSqlQueryResult<'c>;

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

    async fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> Result<u64>
    where
        'c: 'p,
    {
        self.inner.execute_batch(sql).await
    }

    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        self.inner.begin()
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

    async fn close(&mut self) -> Result<()> {
        self.inner.close().await
    }

    async fn is_healthy(&mut self) -> bool {
        self.inner.is_healthy().await
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = rsql_driver_postgresql::get_metadata(&mut DynConnectionRef(self)).await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(RedshiftSqlDialect {})
    }

    fn match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        self.inner.match_statement(statement)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::Driver as DynDriverTrait;

    #[test]
    fn test_driver_identifier_and_debug() {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "redshift");
        assert_eq!(DynDriverTrait::identifier(&driver), "redshift");
        assert_eq!(format!("{driver:?}"), "Driver");
    }

    #[tokio::test]
    async fn test_driver_connect_invalid_url() {
        let driver = Driver;
        assert!(matches!(
            TypedDriver::connect(&driver, "not a valid url")
                .await
                .map_err(Error::into_kind),
            Err(rsql_driver::ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            DynDriverTrait::connect(&driver, "not a valid url")
                .await
                .map_err(Error::into_kind),
            Err(rsql_driver::ErrorKind::InvalidUrl(_))
        ));
    }

    // postgresql_embedded does not publish a PostgreSQL asset for Windows ARM.
    #[cfg(not(all(target_os = "windows", target_arch = "aarch64")))]
    #[tokio::test]
    async fn test_embedded_connection_full_lifecycle() -> Result<()> {
        use rsql_driver::{QueryResult, QueryResultExt, Row, RowExt, TypedTransaction, Value};

        let url = "redshift://?embedded=true";
        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, url).await?;
        assert_eq!(conn.url(), url);
        assert!(format!("{conn:?}").contains("Connection"));
        assert!(conn.is_healthy().await);

        let dialect = conn.dialect();
        assert!(dialect.is_delimited_identifier_start('"'));

        let _ = conn
            .execute_batch(
                "CREATE TABLE rs_items (id INT4 PRIMARY KEY, name TEXT);
                 INSERT INTO rs_items VALUES (1, 'alpha');",
            )
            .await?;

        let inserted = conn
            .execute_refs(
                "INSERT INTO rs_items (id, name) VALUES (?, ?)",
                &[ValueRef::I32(2), ValueRef::Str("beta")],
            )
            .await?;
        assert_eq!(inserted, 1);

        let mut qr = conn
            .query_refs(
                "SELECT id, name FROM rs_items WHERE id = ?",
                &[ValueRef::I32(2)],
            )
            .await?;
        assert_eq!(
            qr.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "name"]
        );
        let row = qr.next().await?;
        assert!(row.is_some());
        let row = row.expect("expected row");
        assert_eq!(row.get::<i32>(0)?, 2);
        assert_eq!(row.get::<&str>(1)?, "beta");
        assert!(qr.next().await?.is_none());
        drop(qr);

        let insert_stmt = conn
            .prepare("INSERT INTO rs_items (id, name) VALUES (?, ?)")
            .await?;
        let affected = conn
            .execute_prepared_refs(&insert_stmt, &[ValueRef::I32(3), ValueRef::Str("gamma")])
            .await?;
        assert_eq!(affected, 1);

        let select_stmt = conn
            .prepare("SELECT id, name FROM rs_items WHERE id = ?")
            .await?;
        let mut qr = conn
            .query_prepared_refs(&select_stmt, &[ValueRef::I32(3)])
            .await?;
        let row = qr.next().await?;
        assert!(row.is_some());
        let row = row.expect("expected row");
        assert_eq!(
            row.to_owned_values()?,
            vec![Value::I32(3), Value::String("gamma".to_string())]
        );
        drop(qr);

        let metadata = conn.metadata().await?;
        assert!(metadata.current_catalog().is_some());

        // Exercise transaction and dirty/reset forwarding
        let tx = conn.begin_transaction().await?;
        tx.commit().await?;
        let dtx = conn.begin().await?;
        dtx.rollback().await?;
        assert!(!conn.is_dirty());
        conn.mark_dirty();
        assert!(conn.is_dirty());
        conn.reset().await?;
        assert!(!conn.is_dirty());

        // Debug output must redact embedded passwords and sensitive query parameters
        conn.url = "redshift://admin:SuperSecretPw@host:5439/dev?access_token=Tok999".to_string();
        let debug_str = format!("{conn:?}");
        assert!(!debug_str.contains("SuperSecretPw"));
        assert!(!debug_str.contains("Tok999"));
        assert!(debug_str.contains("admin:***@host:5439/dev?access_token=***"));

        conn.close().await?;
        assert!(!conn.is_healthy().await);
        Ok(())
    }

    #[cfg(not(all(target_os = "windows", target_arch = "aarch64")))]
    #[tokio::test]
    async fn test_dyn_driver_connect() -> Result<()> {
        let driver = Driver;
        let mut conn = DynDriverTrait::connect(&driver, "redshift://?embedded=true").await?;
        assert_eq!(conn.url(), "redshift://?embedded=true");
        conn.close().await?;
        Ok(())
    }
}
