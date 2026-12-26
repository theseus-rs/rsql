use crate::metadata;
use crate::results::ClickHouseQueryResult;
use clickhouse::Client;
use rsql_driver::Error::{InvalidUrl, IoError};
use rsql_driver::{DynConnectionRef, Metadata, Result, TypedConnection, ValueRef};
use sqlparser::dialect::{ClickHouseDialect, Dialect};
use std::collections::HashMap;
use std::future::{Future, ready};
use std::sync::Arc;
use url::Url;

const PACKAGE_NAME: &str = env!("CARGO_PKG_NAME");
const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");

pub struct Connection {
    url: String,
    client: Client,
}

impl Connection {
    /// Create a connection from a `ClickHouse` URL.
    ///
    /// # Errors
    /// Returns an error if the URL or a connection parameter is invalid.
    pub fn new(url: &str) -> Result<Self> {
        let parsed_url = Url::parse(url).map_err(|error| InvalidUrl(error.to_string()))?;
        let parameters: HashMap<String, String> = parsed_url.query_pairs().into_owned().collect();

        let host = parsed_url.host_str().unwrap_or("localhost");
        let port = parsed_url.port().unwrap_or(8123);
        let username = parsed_url.username();
        let password = parsed_url.password();
        let database = parsed_url.path().trim_start_matches('/');

        let scheme = parameters
            .get("scheme")
            .cloned()
            .unwrap_or_else(|| "https".to_string());
        let client_url = format!("{scheme}://{host}:{port}");

        let mut client = Client::default()
            .with_product_info(PACKAGE_NAME, PACKAGE_VERSION)
            .with_url(client_url);

        if !username.is_empty() {
            client = client.with_user(username);
        }

        if let Some(pwd) = password {
            client = client.with_password(pwd);
        }

        if let Some(jwt) = parameters.get("access_token") {
            client = client.with_access_token(jwt.clone());
        }

        if !database.is_empty() {
            client = client.with_database(database.to_string());
        }

        Ok(Self {
            url: url.to_string(),
            client,
        })
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = ClickHouseQueryResult;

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
        let mut query = self.client.query(sql);
        for value in params {
            query = bind_clickhouse_value(query, value);
        }
        query
            .execute()
            .await
            .map_err(|error| IoError(error.to_string()))?;
        Ok(0)
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let mut query = self.client.query(sql);
        for value in params {
            query = bind_clickhouse_value(query, value);
        }
        let cursor = query
            .fetch_bytes("RowBinaryWithNamesAndTypes")
            .map_err(|error| IoError(error.to_string()))?;
        ClickHouseQueryResult::from_cursor(cursor).await
    }

    fn close(&mut self) -> impl Future<Output = Result<()>> + Send {
        ready(Ok(()))
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = metadata::get_metadata(&mut DynConnectionRef(self)).await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(ClickHouseDialect {})
    }
}

fn bind_clickhouse_value(
    query: clickhouse::query::Query,
    value: &ValueRef<'_>,
) -> clickhouse::query::Query {
    match value {
        ValueRef::Null => query.bind(Option::<&str>::None),
        ValueRef::Bool(v) => query.bind(*v),
        ValueRef::I8(v) => query.bind(*v),
        ValueRef::I16(v) => query.bind(*v),
        ValueRef::I32(v) => query.bind(*v),
        ValueRef::I64(v) => query.bind(*v),
        ValueRef::I128(v) => query.bind(v.to_string()),
        ValueRef::U8(v) => query.bind(*v),
        ValueRef::U16(v) => query.bind(*v),
        ValueRef::U32(v) => query.bind(*v),
        ValueRef::U64(v) => query.bind(*v),
        ValueRef::U128(v) => query.bind(v.to_string()),
        ValueRef::F32(v) => query.bind(*v),
        ValueRef::F64(v) => query.bind(*v),
        ValueRef::Str(v) => query.bind(*v),
        ValueRef::Bytes(v) => query.bind(*v),
        _ => query.bind(value.to_string()),
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("url", &self.url)
            .field("client", &"<ClickHouse Client>")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::test_helpers::{
        read_http_request, write_header, write_http_response, write_str,
    };
    use jiff::civil::{Date, DateTime, Time};
    use rsql_driver::{QueryResultExt, RowExt, TypedConnection, TypedConnectionExt};
    use rust_decimal::Decimal;
    use tokio::net::TcpListener;
    use uuid::Uuid;

    #[test]
    fn test_connection_new_variants() -> Result<()> {
        let url = "clickhouse://user:password@localhost:8123/database?scheme=http";
        let connection = Connection::new(url)?;
        assert_eq!(connection.url(), url);
        let debug = format!("{connection:?}");
        assert!(debug.contains("Connection"));
        assert!(debug.contains("<ClickHouse Client>"));
        assert!(connection.dialect().is::<ClickHouseDialect>());

        let jwt_conn = Connection::new("clickhouse://localhost:8123/database?access_token=jwt")?;
        assert_eq!(
            jwt_conn.url(),
            "clickhouse://localhost:8123/database?access_token=jwt"
        );

        let minimal = Connection::new("clickhouse://localhost")?;
        assert_eq!(minimal.url(), "clickhouse://localhost");

        let no_host = Connection::new("clickhouse:///mydb")?;
        assert_eq!(no_host.url(), "clickhouse:///mydb");

        assert!(Connection::new("://invalid-url").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_connection_close() -> Result<()> {
        let mut connection = Connection::new("clickhouse://localhost:8123?scheme=http")?;
        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_refs_all_value_types_and_error() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server = tokio::spawn(async move {
            // Request 1: 200 OK
            let (mut socket, _) = listener.accept().await.expect("accept 1");
            let _req = read_http_request(&mut socket).await;
            write_http_response(&mut socket, "200 OK", &[]).await;

            // Request 2: 500 error
            let (mut socket, _) = listener.accept().await.expect("accept 2");
            let _req = read_http_request(&mut socket).await;
            write_http_response(&mut socket, "500 Internal Server Error", b"boom").await;
        });

        let url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut connection = Connection::new(&url)?;

        let bytes = [1u8, 2, 3];
        let params = [
            ValueRef::Null,
            ValueRef::Bool(true),
            ValueRef::I8(-1),
            ValueRef::I16(-2),
            ValueRef::I32(-3),
            ValueRef::I64(-4),
            ValueRef::I128(-5),
            ValueRef::U8(1),
            ValueRef::U16(2),
            ValueRef::U32(3),
            ValueRef::U64(4),
            ValueRef::U128(5),
            ValueRef::F32(1.5),
            ValueRef::F64(2.5),
            ValueRef::Str("hello"),
            ValueRef::Bytes(&bytes),
            ValueRef::Decimal(Decimal::new(123, 2)),
            ValueRef::Date(Date::constant(2024, 1, 2)),
            ValueRef::Time(Time::constant(10, 20, 30, 0)),
            ValueRef::DateTime(DateTime::constant(2024, 1, 2, 10, 20, 30, 0)),
            ValueRef::Uuid(Uuid::nil()),
        ];
        let sql = "INSERT INTO t VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)";
        let affected = connection.execute_refs(sql, &params).await?;
        assert_eq!(affected, 0);

        let err = connection.execute("SELECT 1", &[]).await;
        assert!(err.is_err());

        server.await.map_err(|error| IoError(error.to_string()))?;
        Ok(())
    }

    #[tokio::test]
    async fn test_query_refs_with_params_and_error() -> Result<()> {
        let mut payload = Vec::new();
        write_header(&mut payload, &[("k", "Int32"), ("v", "String")]);
        payload.extend_from_slice(&[42, 0, 0, 0]);
        write_str(&mut payload, "ok");

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept 1");
            let _req = read_http_request(&mut socket).await;
            write_http_response(&mut socket, "200 OK", &payload).await;

            let (mut socket, _) = listener.accept().await.expect("accept 2");
            let _req = read_http_request(&mut socket).await;
            write_http_response(&mut socket, "500 Internal Server Error", b"query failed").await;
        });

        let url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut connection = Connection::new(&url)?;

        let params = [ValueRef::I32(42), ValueRef::Str("ok")];
        let mut result = connection.query_refs("SELECT ?, ?", &params).await?;
        let row = result
            .next()
            .await?
            .ok_or_else(|| IoError("expected row".to_string()))?;
        assert_eq!(row.get::<i32>(0)?, 42);
        assert_eq!(row.get::<&str>(1)?, "ok");
        assert!(result.next().await?.is_none());
        drop(result);

        let err = connection.query("SELECT 1", &[]).await;
        assert!(err.is_err());

        server.await.map_err(|error| IoError(error.to_string()))?;
        Ok(())
    }
}
