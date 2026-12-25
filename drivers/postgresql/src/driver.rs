use crate::metadata;
use crate::results::{PgColKind, PostgreSqlQueryResult, build_schema_and_decoders};
use futures_util::TryStreamExt;
use postgresql_embedded::{PostgreSQL, Settings, Status, VersionReq};
use rsql_driver::Error::{ConversionError, InvalidUrl, IoError};
use rsql_driver::{
    DynConnectionRef, Error, Metadata, Result, ResultSchema, Statement, StatementCache,
    StatementMetadata, TypedConnection, TypedDriver, ValueRef, convert_to_numbered_placeholders,
    default_match_statement,
};
use sqlparser::ast::Statement as SqlStatement;
use sqlparser::dialect::{Dialect, PostgreSqlDialect};
use sqlx::postgres::{PgArguments, PgConnectOptions};
use sqlx::{
    Arguments, AssertSqlSafe, Connection as SqlxConnection, Executor, PgConnection, Row as SqlxRow,
    SqlSafeStr, SqlStr,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use tracing::debug;
use url::Url;

const POSTGRESQL_EMBEDDED_VERSION: &str = "=18.6.1";

#[derive(Clone, Debug)]
struct CachedPgStatement {
    sql: SqlStr,
    schema: Arc<ResultSchema>,
    decoders: Arc<[PgColKind]>,
    has_extras: bool,
}

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "postgresql"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url).map_err(|error| InvalidUrl(error.to_string()))?;
        let password = parsed_url.password().map(ToString::to_string);
        Connection::new(url, password).await
    }
}

rsql_driver::impl_dyn_driver!(Driver);

#[derive(Debug)]
pub struct Connection {
    url: String,
    postgresql: Option<PostgreSQL>,
    inner: Option<PgConnection>,
    statement_cache: StatementCache<String, CachedPgStatement>,
}

impl Connection {
    /// Creates a new connection to the `PostgreSQL` database.
    ///
    /// # Errors
    /// Returns an error if the connection to the database fails.
    pub async fn new(url: &str, password: Option<String>) -> Result<Self> {
        let parsed_url = Url::parse(url)?;
        let query_parameters: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();
        let embedded = query_parameters
            .get("embedded")
            .is_some_and(|value| value == "true");
        let mut database_url = url.to_string();

        let postgresql = if embedded {
            let mut settings =
                Settings::from_url(url).map_err(|error| IoError(error.to_string()))?;

            if !query_parameters.contains_key("version") {
                let version = VersionReq::from_str(POSTGRESQL_EMBEDDED_VERSION)
                    .map_err(|error| IoError(error.to_string()))?;
                settings.version = version;
            }
            if let Some(config_dir) = query_parameters.get("installation_dir") {
                settings.installation_dir = PathBuf::from(config_dir);
            }
            if let Some(password) = password {
                settings.password = password;
            }

            let mut postgresql = PostgreSQL::new(settings);
            postgresql
                .setup()
                .await
                .map_err(|error| IoError(error.to_string()))?;
            let version = postgresql.settings().version.clone();
            debug!("Starting embedded PostgreSQL {version} server");
            postgresql
                .start()
                .await
                .map_err(|error| IoError(error.to_string()))?;

            let database_name = "embedded";
            postgresql
                .create_database(database_name)
                .await
                .map_err(|error| IoError(error.to_string()))?;
            let settings = postgresql.settings();
            database_url = settings.url(database_name);
            Some(postgresql)
        } else {
            None
        };

        let options = PgConnectOptions::from_str(database_url.as_str())
            .map_err(|error| Error::connection(error.to_string()))?;
        let connection = PgConnection::connect_with(&options)
            .await
            .map_err(|error| Error::connection(error.to_string()))?;

        Ok(Self {
            url: url.to_string(),
            postgresql,
            inner: Some(connection),
            statement_cache: StatementCache::default(),
        })
    }

    fn conn_mut(&mut self) -> Result<&mut PgConnection> {
        self.inner
            .as_mut()
            .ok_or_else(|| Error::connection("PostgreSQL connection is closed"))
    }

    async fn query_internal<'c>(
        &'c mut self,
        sql: SqlStr,
        params: &[ValueRef<'_>],
        cached: Option<(Arc<ResultSchema>, Arc<[PgColKind]>, bool)>,
    ) -> Result<PostgreSqlQueryResult<'c>> {
        let args = bind_pg_params(params)?;
        let conn = self.conn_mut()?;
        let mut stream = sqlx::query_with(sql, args).fetch(conn);
        let first_row = stream
            .try_next()
            .await
            .map_err(|error| map_sqlx_error(&error))?;

        if let Some(row) = first_row {
            let (schema, decoders, has_extras) = if let Some(cached) = cached
                && !cached.1.is_empty()
            {
                cached
            } else {
                build_schema_and_decoders(row.columns(), None)
            };
            Ok(PostgreSqlQueryResult::new(
                schema,
                decoders,
                has_extras,
                Some(row),
                Some(stream),
            ))
        } else {
            let (schema, decoders, has_extras) =
                cached.unwrap_or_else(|| (ResultSchema::empty(), Arc::from([]), false));
            Ok(PostgreSqlQueryResult::new(
                schema, decoders, has_extras, None, None,
            ))
        }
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
        let rewritten = convert_to_numbered_placeholders(sql);
        let sql_str = self.statement_cache.get(rewritten.as_ref()).map_or_else(
            || AssertSqlSafe(rewritten.as_ref()).into_sql_str(),
            |cached| cached.sql.clone(),
        );
        let args = bind_pg_params(params)?;
        let conn = self.conn_mut()?;
        let rows = sqlx::query_with(sql_str, args)
            .execute(conn)
            .await
            .map_err(|error| map_sqlx_error(&error))?
            .rows_affected();
        Ok(rows)
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let rewritten = convert_to_numbered_placeholders(sql);
        let cached = self.statement_cache.get(rewritten.as_ref()).cloned();
        let (sql_str, meta) = match cached {
            Some(entry) => (
                entry.sql,
                Some((entry.schema, entry.decoders, entry.has_extras)),
            ),
            None => (AssertSqlSafe(rewritten.as_ref()).into_sql_str(), None),
        };
        self.query_internal(sql_str, params, meta).await
    }

    async fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> Result<Statement>
    where
        'c: 'p,
    {
        let rewritten = convert_to_numbered_placeholders(sql);
        if let Some(cached) = self.statement_cache.get(rewritten.as_ref()) {
            return Ok(Statement::with_rewritten_sql(
                sql,
                rewritten.as_ref(),
                Arc::clone(&cached.schema),
            ));
        }

        let sql_str = AssertSqlSafe(rewritten.as_ref()).into_sql_str();
        let conn = self.conn_mut()?;
        let desc = conn
            .describe(sql_str.clone())
            .await
            .map_err(|error| map_sqlx_error(&error))?;
        let (schema, decoders, has_extras) =
            build_schema_and_decoders(desc.columns(), Some(&desc.nullable));

        self.statement_cache.insert(
            rewritten.as_ref().to_string(),
            CachedPgStatement {
                sql: sql_str,
                schema: Arc::clone(&schema),
                decoders,
                has_extras,
            },
        );

        Ok(Statement::with_rewritten_sql(
            sql,
            rewritten.as_ref(),
            schema,
        ))
    }

    async fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        'c: 'p,
    {
        let effective = stmt.effective_sql();
        let sql_str = self.statement_cache.get(effective).map_or_else(
            || AssertSqlSafe(effective).into_sql_str(),
            |cached| cached.sql.clone(),
        );
        let args = bind_pg_params(params)?;
        let conn = self.conn_mut()?;
        let rows = sqlx::query_with(sql_str, args)
            .execute(conn)
            .await
            .map_err(|error| map_sqlx_error(&error))?
            .rows_affected();
        Ok(rows)
    }

    async fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let effective = stmt.effective_sql();
        let cached = self.statement_cache.get(effective).cloned();
        let (sql_str, meta) = match cached {
            Some(entry) => (
                entry.sql,
                Some((entry.schema, entry.decoders, entry.has_extras)),
            ),
            None => (
                AssertSqlSafe(effective).into_sql_str(),
                if stmt.schema().is_empty() {
                    None
                } else {
                    Some((Arc::clone(stmt.schema()), Arc::from([]), false))
                },
            ),
        };
        self.query_internal(sql_str, params, meta).await
    }

    async fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> Result<u64>
    where
        'c: 'p,
    {
        let conn = self.conn_mut()?;
        let res = sqlx::raw_sql(AssertSqlSafe(sql))
            .execute(conn)
            .await
            .map_err(|error| map_sqlx_error(&error))?;
        Ok(res.rows_affected())
    }

    async fn close(&mut self) -> Result<()> {
        if let Some(conn) = self.inner.take() {
            conn.close()
                .await
                .map_err(|error| IoError(error.to_string()))?;
        }

        if let Some(postgresql) = &self.postgresql
            && postgresql.status() == Status::Started
            && let Err(error) = postgresql.stop().await
        {
            return Err(IoError(error.to_string()));
        }

        Ok(())
    }

    async fn is_healthy(&mut self) -> bool {
        match &mut self.inner {
            Some(conn) => conn.ping().await.is_ok(),
            None => false,
        }
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = metadata::get_metadata(&mut DynConnectionRef(self)).await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(PostgreSqlDialect {})
    }

    fn match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        let default = default_match_statement(statement);
        match default {
            StatementMetadata::Unknown => match statement {
                SqlStatement::CreateExtension { .. } | SqlStatement::CreateFunction { .. } => {
                    StatementMetadata::DDL
                }
                _ => StatementMetadata::Unknown,
            },
            other => other,
        }
    }
}

pub(crate) fn map_sqlx_error(error: &sqlx::Error) -> Error {
    match error {
        sqlx::Error::Database(db_err) => {
            let sqlstate = db_err.code().map(std::borrow::Cow::into_owned);
            let retryable = matches!(sqlstate.as_deref(), Some("40001" | "40P01" | "55P03"));
            Error::query_with_state(db_err.message().to_string(), sqlstate, retryable)
        }
        sqlx::Error::Io(_) | sqlx::Error::Protocol(_) | sqlx::Error::Tls(_) => {
            Error::connection(error.to_string())
        }
        _ => IoError(error.to_string()),
    }
}

fn bind_pg_params(params: &[ValueRef<'_>]) -> Result<PgArguments> {
    let mut args = PgArguments::default();
    for value in params {
        let bind_res = match value {
            ValueRef::Null => args.add(None::<String>),
            ValueRef::Bool(v) => args.add(*v),
            ValueRef::I8(v) => args.add(i16::from(*v)),
            ValueRef::I16(v) => args.add(*v),
            ValueRef::I32(v) => args.add(*v),
            ValueRef::I64(v) => args.add(*v),
            ValueRef::U8(v) => args.add(i16::from(*v)),
            ValueRef::U16(v) => args.add(i32::from(*v)),
            ValueRef::U32(v) => args.add(i64::from(*v)),
            ValueRef::U64(v) => args.add((*v).cast_signed()),
            ValueRef::F32(v) => args.add(*v),
            ValueRef::F64(v) => args.add(*v),
            ValueRef::Str(v) => args.add(*v),
            ValueRef::Bytes(v) => args.add(*v),
            ValueRef::Decimal(v) => args.add(*v),
            ValueRef::Date(v) => {
                let d = chrono::NaiveDate::from_ymd_opt(
                    i32::from(v.year()),
                    u32::try_from(v.month())?,
                    u32::try_from(v.day())?,
                )
                .ok_or_else(|| ConversionError(format!("invalid date: {v}")))?;
                args.add(d)
            }
            ValueRef::Time(v) => {
                let t = chrono::NaiveTime::from_hms_nano_opt(
                    u32::try_from(v.hour())?,
                    u32::try_from(v.minute())?,
                    u32::try_from(v.second())?,
                    u32::try_from(v.subsec_nanosecond())?,
                )
                .ok_or_else(|| ConversionError(format!("invalid time: {v}")))?;
                args.add(t)
            }
            ValueRef::DateTime(v) => {
                let d = chrono::NaiveDate::from_ymd_opt(
                    i32::from(v.year()),
                    u32::try_from(v.month())?,
                    u32::try_from(v.day())?,
                )
                .ok_or_else(|| ConversionError(format!("invalid date: {v}")))?;
                let t = chrono::NaiveTime::from_hms_nano_opt(
                    u32::try_from(v.hour())?,
                    u32::try_from(v.minute())?,
                    u32::try_from(v.second())?,
                    u32::try_from(v.subsec_nanosecond())?,
                )
                .ok_or_else(|| ConversionError(format!("invalid time: {v}")))?;
                args.add(chrono::NaiveDateTime::new(d, t))
            }
            ValueRef::Uuid(v) => args.add(*v),
            other => args.add(other.to_string()),
        };
        bind_res.map_err(|error| IoError(error.to_string()))?;
    }
    Ok(args)
}

// postgresql_embedded does not publish a PostgreSQL asset for Windows ARM.
#[cfg(all(test, not(all(target_os = "windows", target_arch = "aarch64"))))]
mod test {
    use crate::Driver;
    use jiff::tz::Offset;
    use jiff::{Timestamp, civil};
    use rsql_driver::{ConnectionExt, Driver as _, QueryResult, QueryResultExt, Result, Value};
    use serde_json::json;
    use std::str::FromStr;

    const DATABASE_URL: &str = "postgresql://?embedded=true";

    #[tokio::test]
    async fn test_driver_connect() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;
        assert_eq!(DATABASE_URL, connection.url());
        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_connection_interface() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute("CREATE TABLE person (id INTEGER, name VARCHAR(20))", &[])
            .await?;

        let rows = connection
            .execute("INSERT INTO person (id, name) VALUES (1, 'foo')", &[])
            .await?;
        assert_eq!(rows, 1);

        let mut query_result = connection.query("SELECT id, name FROM person", &[]).await?;
        assert_eq!(
            query_result.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "name"]
        );
        let row = query_result.next().await?.expect("row");
        assert_eq!(
            row.to_owned_values()?,
            vec![Value::I32(1), Value::String("foo".to_string())]
        );
        assert!(query_result.next().await?.is_none());
        drop(query_result);

        let metadata = connection.metadata().await?;
        let catalog = metadata.current_catalog().expect("catalog");
        let schema = catalog.current_schema().expect("schema");
        assert!(schema.tables().any(|table| table.name() == "person"));

        connection.close().await?;
        Ok(())
    }

    async fn test_data_type(sql: &str) -> Result<Option<Value>> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let mut query_result = connection.query(sql, &[]).await?;
        let mut value: Option<Value> = None;

        assert_eq!(query_result.schema().len(), 1);

        if let Some(row) = query_result.next().await? {
            assert_eq!(row.len(), 1);
            value = Some(row.get_ref(0)?.into_owned());
        }
        assert!(query_result.next().await?.is_none());
        drop(query_result);

        connection.close().await?;
        Ok(value)
    }

    #[tokio::test]
    async fn test_data_type_bytes() -> Result<()> {
        let result = test_data_type("SELECT CAST('1' as bytea)").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::Bytes(vec![49]));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_string() -> Result<()> {
        let result = test_data_type("SELECT CAST('foo' as char(3))").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::String("foo".to_string()));

        let result = test_data_type("SELECT CAST('foo' as varchar(5))").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::String("foo".to_string()));

        let result = test_data_type("SELECT 'foo'::TEXT").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::String("foo".to_string()));

        let result = test_data_type("SELECT ARRAY['foo','bar']::TEXT[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::String("foo".to_string())));
            assert_eq!(value.get(1), Some(&Value::String("bar".to_string())));
        }

        let result = test_data_type("SELECT CAST(B'101' as bit(3))").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::String("101".to_string()));

        let result =
            test_data_type("SELECT ARRAY[CAST(B'10' as bit(2)), CAST(B'101' as bit(3))]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::String("10".to_string())));
            assert_eq!(value.get(1), Some(&Value::String("101".to_string())));
        }

        let result = test_data_type("SELECT CAST(B'10101' as bit varying(5))").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::String("10101".to_string()));

        let result = test_data_type(
            "SELECT ARRAY[CAST(B'10' as bit varying(5)), CAST(B'101' as bit varying(5))]",
        )
        .await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::String("10".to_string())));
            assert_eq!(value.get(1), Some(&Value::String("101".to_string())));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_i16() -> Result<()> {
        let result = test_data_type("SELECT 32767::INT2").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::I16(32_767));

        let result = test_data_type("SELECT ARRAY[0,32767]::INT2[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::I16(0)));
            assert_eq!(value.get(1), Some(&Value::I16(32_767)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_i32() -> Result<()> {
        let result = test_data_type("SELECT 2147483647::INT4").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::I32(2_147_483_647));

        let result = test_data_type("SELECT ARRAY[0,2147483647]::INT4[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::I32(0)));
            assert_eq!(value.get(1), Some(&Value::I32(2_147_483_647)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_i64() -> Result<()> {
        let result = test_data_type("SELECT 2147483647::INT8").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::I64(2_147_483_647));

        let result = test_data_type("SELECT ARRAY[0,2147483647]::INT8[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::I64(0)));
            assert_eq!(value.get(1), Some(&Value::I64(2_147_483_647)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_bool() -> Result<()> {
        let result = test_data_type("SELECT 1::BOOL").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::Bool(true));

        let result = test_data_type("SELECT ARRAY[0,1]::BOOL[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::Bool(false)));
            assert_eq!(value.get(1), Some(&Value::Bool(true)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_f32() -> Result<()> {
        let result = test_data_type("SELECT 1.234::FLOAT4").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::F32(1.234));

        let result = test_data_type("SELECT ARRAY[0,1.234]::FLOAT4[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::F32(0.0)));
            assert_eq!(value.get(1), Some(&Value::F32(1.234)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_f64() -> Result<()> {
        let result = test_data_type("SELECT 1.234::FLOAT8").await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::F64(1.234));

        let result = test_data_type("SELECT ARRAY[0,1.234]::FLOAT8[]").await?;
        assert!(result.is_some());
        if let Some(Value::Array(value)) = result {
            assert_eq!(value.len(), 2);
            assert_eq!(value.first(), Some(&Value::F64(0.0)));
            assert_eq!(value.get(1), Some(&Value::F64(1.234)));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_decimal() -> Result<()> {
        let result = test_data_type("SELECT 1.23::DECIMAL(10,2)").await?;
        let value = result.expect("value is None");
        assert_eq!(
            value,
            Value::Decimal(rust_decimal::Decimal::from_str("1.23").expect("invalid decimal"))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_date() -> Result<()> {
        let result = test_data_type("SELECT CAST('1983-01-01' as date)").await?;
        let value = result.expect("value is None");
        let date = civil::date(1983, 1, 1);
        assert_eq!(value, Value::Date(date));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_time() -> Result<()> {
        let result = test_data_type("SELECT CAST('1:23:45' as time)").await?;
        let value = result.expect("value is None");
        let time = civil::time(1, 23, 45, 0);
        assert_eq!(value, Value::Time(time));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_date_time() -> Result<()> {
        let result = test_data_type("SELECT CAST('1983-01-01 1:23:45' as timestamp)").await?;
        let value = result.expect("value is None");
        let date_time = civil::datetime(1983, 1, 1, 1, 23, 45, 0);
        assert_eq!(value, Value::DateTime(date_time));

        let now = Offset::UTC.to_datetime(Timestamp::now());
        let result = test_data_type("SELECT now()").await?;
        let value = result.expect("value is None");
        if let Value::DateTime(value) = value {
            assert!(value > now);
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_json() -> Result<()> {
        let result = test_data_type(r#"SELECT CAST('{"key": "value"}' as json)"#).await?;
        let value = result.expect("value is None");
        assert_eq!(value, Value::from(json!({"key": "value"})));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_null() -> Result<()> {
        let result = test_data_type("SELECT pg_sleep(0)").await?;
        assert_eq!(result, Some(Value::Null));
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_not_supported() -> Result<()> {
        let result = test_data_type("SELECT CAST('<a>b</a> as xml)").await;
        assert!(result.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_prepare_params_batch_and_streaming() -> Result<()> {
        use rsql_driver::{LimitQueryResult, RowExt, ToSql};

        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;
        assert!(connection.is_healthy().await);

        let _ = connection
            .execute_batch(
                "CREATE TABLE items (id INTEGER, name TEXT, payload BYTEA, amount NUMERIC(10, 2));
                 INSERT INTO items VALUES (1, 'seed', '\\x0102'::bytea, 10.50);",
            )
            .await?;

        let blob = vec![3u8, 4, 5];
        let dec = rust_decimal::Decimal::from_str("42.75").expect("decimal");
        let inserted = connection
            .execute(
                "INSERT INTO items (id, name, payload, amount) VALUES (?, ?, ?, ?)",
                &[&2i32, &"hello", &blob as &dyn ToSql, &dec],
            )
            .await?;
        assert_eq!(inserted, 1);

        let stmt = connection
            .prepare("SELECT id, name, payload, amount FROM items WHERE id = ?")
            .await?;
        assert_eq!(
            stmt.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "name", "payload", "amount"]
        );

        let mut res = connection.query_prepared(&stmt, &[&2i32]).await?;
        let row = res.next().await?.expect("row");
        assert_eq!(row.get::<i32>(0)?, 2);
        assert_eq!(row.get::<&str>(1)?, "hello");
        assert_eq!(row.get::<&[u8]>(2)?, &[3u8, 4, 5]);
        assert_eq!(row.get::<rust_decimal::Decimal>(3)?, dec);
        assert!(res.next().await?.is_none());
        drop(res);

        // Stream 2000 rows + early drop via LimitQueryResult + verify connection remains usable
        let stream = connection
            .query(
                "SELECT g::INT4 AS id, 'v_' || g AS label FROM generate_series(1, 2000) g",
                &[],
            )
            .await?;
        let mut limited = LimitQueryResult::new(stream, 50);
        let mut count = 0usize;
        while let Some(row) = limited.next().await? {
            assert!(row.get::<&str>(1)?.starts_with("v_"));
            count += 1;
        }
        assert_eq!(count, 50);
        assert!(limited.truncated());
        drop(limited);

        let mut check = connection.query("SELECT 99::INT4", &[]).await?;
        assert_eq!(check.next().await?.expect("row").get::<i32>(0)?, 99);
        drop(check);

        connection.close().await?;
        Ok(())
    }

    #[test]
    fn test_map_sqlx_error_variants() {
        use super::*;
        use sqlx::error::{DatabaseError, ErrorKind};
        use std::borrow::Cow;
        use std::error::Error as StdError;
        use std::fmt;

        #[derive(Debug)]
        struct MockDbError {
            message: String,
            code: Option<String>,
        }
        impl fmt::Display for MockDbError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.message)
            }
        }
        impl StdError for MockDbError {}
        impl DatabaseError for MockDbError {
            fn message(&self) -> &str {
                &self.message
            }
            fn code(&self) -> Option<Cow<'_, str>> {
                self.code.as_deref().map(Cow::Borrowed)
            }
            fn as_error(&self) -> &(dyn StdError + Send + Sync + 'static) {
                self
            }
            fn as_error_mut(&mut self) -> &mut (dyn StdError + Send + Sync + 'static) {
                self
            }
            fn into_error(self: Box<Self>) -> Box<dyn StdError + Send + Sync + 'static> {
                self
            }
            fn kind(&self) -> ErrorKind {
                ErrorKind::Other
            }
        }

        let mut sample = MockDbError {
            message: "msg".to_string(),
            code: None,
        };
        assert_eq!(format!("{sample}"), "msg");
        assert_eq!(sample.kind(), ErrorKind::Other);
        assert_eq!(sample.as_error().to_string(), "msg");
        assert_eq!(sample.as_error_mut().to_string(), "msg");
        assert_eq!(Box::new(sample).into_error().to_string(), "msg");

        for code in ["40001", "40P01", "55P03"] {
            let err = sqlx::Error::Database(Box::new(MockDbError {
                message: "transient".to_string(),
                code: Some(code.to_string()),
            }));
            let mapped = map_sqlx_error(&err);
            assert!(mapped.is_retryable());
            assert_eq!(mapped.sqlstate(), Some(code));
        }
        let non_retryable = sqlx::Error::Database(Box::new(MockDbError {
            message: "syntax".to_string(),
            code: Some("42601".to_string()),
        }));
        assert!(!map_sqlx_error(&non_retryable).is_retryable());

        assert!(matches!(
            map_sqlx_error(&sqlx::Error::Io(std::io::Error::other("io"))),
            Error::Connection(_)
        ));
        assert!(matches!(
            map_sqlx_error(&sqlx::Error::Protocol("proto".to_string())),
            Error::Connection(_)
        ));
        assert!(matches!(
            map_sqlx_error(&sqlx::Error::Tls(Box::new(std::io::Error::other("tls")))),
            Error::Connection(_)
        ));
        assert!(matches!(
            map_sqlx_error(&sqlx::Error::RowNotFound),
            IoError(_)
        ));
    }

    #[test]
    fn test_driver_identifier_and_bind_pg_params() -> Result<()> {
        use super::*;
        use rsql_driver::{ArrayRef, Driver as DynDriverTrait};

        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "postgresql");
        assert_eq!(DynDriverTrait::identifier(&driver), "postgresql");
        assert_eq!(format!("{driver:?}"), "Driver");

        let bytes = [1u8, 2, 3];
        let arr = [Value::I32(1)];
        let json_map = Value::from(json!({"k": 1}));
        let _args = bind_pg_params(&[
            ValueRef::Null,
            ValueRef::Bool(true),
            ValueRef::I8(-8),
            ValueRef::I16(-16),
            ValueRef::I32(-32),
            ValueRef::I64(-64),
            ValueRef::I128(-128),
            ValueRef::U8(8),
            ValueRef::U16(16),
            ValueRef::U32(32),
            ValueRef::U64(64),
            ValueRef::U128(128),
            ValueRef::F32(1.5),
            ValueRef::F64(2.5),
            ValueRef::Str("hello"),
            ValueRef::Bytes(&bytes),
            ValueRef::Decimal(rust_decimal::Decimal::new(1234, 2)),
            ValueRef::Date(civil::date(2024, 6, 15)),
            ValueRef::Time(civil::time(12, 34, 56, 789_000_000)),
            ValueRef::DateTime(civil::datetime(2024, 6, 15, 12, 34, 56, 789_000_000)),
            ValueRef::Uuid(uuid::Uuid::nil()),
            ValueRef::Array(ArrayRef::Borrowed(&arr)),
            json_map.as_ref(),
        ])?;
        Ok(())
    }

    #[tokio::test]
    async fn test_closed_connection_connect_errors_and_match_statement() -> Result<()> {
        use super::*;
        use rsql_driver::Driver as DynDriverTrait;
        use sqlparser::parser::Parser;

        let driver = Driver;
        assert!(matches!(
            TypedDriver::connect(&driver, "not a url").await,
            Err(InvalidUrl(_))
        ));
        assert!(matches!(
            DynDriverTrait::connect(&driver, "not a url").await,
            Err(InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new("http://localhost:5432/db", None).await,
            Err(Error::Connection(_))
        ));
        assert!(matches!(
            Connection::new("postgresql://postgres@127.0.0.1:1/db", None).await,
            Err(Error::Connection(_))
        ));

        let mut conn = Connection {
            url: "postgresql://localhost/test".to_string(),
            postgresql: None,
            inner: None,
            statement_cache: StatementCache::default(),
        };
        assert_eq!(conn.url(), "postgresql://localhost/test");
        assert!(format!("{conn:?}").contains("Connection"));
        assert!(!conn.is_healthy().await);
        conn.close().await?;

        let dialect = conn.dialect();
        for (sql, expected) in [
            ("SELECT 1", StatementMetadata::Query),
            ("INSERT INTO t VALUES (1)", StatementMetadata::DML),
            ("CREATE TABLE t (id INT)", StatementMetadata::DDL),
            (
                "CREATE EXTENSION IF NOT EXISTS pgcrypto",
                StatementMetadata::DDL,
            ),
            (
                "CREATE FUNCTION f() RETURNS INT LANGUAGE SQL AS 'SELECT 1'",
                StatementMetadata::DDL,
            ),
            ("SHOW ALL", StatementMetadata::Unknown),
        ] {
            let stmts = Parser::parse_sql(dialect.as_ref(), sql)
                .map_err(|e| ConversionError(e.to_string()))?;
            if let Some(stmt) = stmts.first() {
                assert_eq!(conn.match_statement(stmt), expected, "sql: {sql}");
            }
        }

        assert!(conn.execute_refs("SELECT 1", &[]).await.is_err());
        assert!(conn.query_refs("SELECT 1", &[]).await.is_err());
        assert!(conn.prepare("SELECT 1").await.is_err());
        assert!(conn.execute_batch("SELECT 1").await.is_err());
        assert!(conn.metadata().await.is_err());

        let uncached_empty = Statement::new("SELECT 1", ResultSchema::empty());
        assert!(
            conn.execute_prepared_refs(&uncached_empty, &[])
                .await
                .is_err()
        );
        assert!(
            conn.query_prepared_refs(&uncached_empty, &[])
                .await
                .is_err()
        );

        let uncached_named = Statement::new("SELECT 2", ResultSchema::from_names(["a"]));
        assert!(
            conn.query_prepared_refs(&uncached_named, &[])
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_embedded_prepared_and_cache_paths() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;

        let _ = conn
            .execute_batch("CREATE TABLE pg_ext (id INT4 PRIMARY KEY, label TEXT);")
            .await?;

        let ins = conn
            .prepare("INSERT INTO pg_ext (id, label) VALUES (?, ?)")
            .await?;
        let ins2 = conn
            .prepare("INSERT INTO pg_ext (id, label) VALUES (?, ?)")
            .await?;
        assert_eq!(ins.effective_sql(), ins2.effective_sql());
        assert_eq!(
            conn.execute_prepared_refs(&ins, &[ValueRef::I32(1), ValueRef::Str("one")])
                .await?,
            1
        );

        let mut empty_qr = conn
            .query_refs("SELECT id FROM pg_ext WHERE id = 999", &[])
            .await?;
        assert!(format!("{empty_qr:?}").contains("PostgreSqlQueryResult"));
        assert!(empty_qr.current_row().is_none());
        assert!(empty_qr.next().await?.is_none());
        drop(empty_qr);

        let sel = conn
            .prepare("SELECT id, label FROM pg_ext WHERE id = ?")
            .await?;
        let mut empty_cached = conn
            .query_prepared_refs(&sel, &[ValueRef::I32(999)])
            .await?;
        assert_eq!(empty_cached.schema().len(), 2);
        assert!(empty_cached.next().await?.is_none());
        drop(empty_cached);

        let mut cached_qr = conn
            .query_refs(
                "SELECT id, label FROM pg_ext WHERE id = ?",
                &[ValueRef::I32(1)],
            )
            .await?;
        assert!(cached_qr.next().await?.is_some());
        drop(cached_qr);

        let uncached_stmt = Statement::new(
            "SELECT id, label FROM pg_ext ORDER BY id",
            ResultSchema::from_names(["id", "label"]),
        );
        let mut uqr = conn.query_prepared_refs(&uncached_stmt, &[]).await?;
        assert!(uqr.next().await?.is_some());
        drop(uqr);

        conn.close().await?;
        assert!(!conn.is_healthy().await);
        Ok(())
    }

    #[tokio::test]
    async fn test_embedded_extended_types_and_errors() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;

        let sql = r#"
            SELECT
                '67e5501c-a4aa-4262-8fb4-62e25b247b4f'::uuid,
                ARRAY['67e5501c-a4aa-4262-8fb4-62e25b247b4f'::uuid],
                42::oid,
                ARRAY[1::oid, 2::oid],
                'A'::"char",
                '{"a":1}'::jsonb,
                ARRAY['{"a":1}'::json],
                ARRAY['{"a":1}'::jsonb],
                ARRAY['\x0102'::bytea],
                ARRAY[1.25::numeric(10,2)],
                ARRAY['2024-01-01'::date],
                ARRAY['01:02:03'::time],
                ARRAY['2024-01-01 01:02:03'::timestamp],
                ARRAY[now()],
                NULL::"char",
                NULL::bit(2),
                NULL::json,
                NULL::int4[]
        "#;
        let mut qr = conn.query_refs(sql, &[]).await?;
        if let Some(row) = qr.next().await? {
            assert_eq!(row.schema().len(), 18);
            assert_eq!(row.len(), 18);
            for idx in 0..14 {
                assert!(!row.get_ref(idx)?.is_null(), "col {idx}");
            }
            for idx in 14..18 {
                assert_eq!(row.get_ref(idx)?, ValueRef::Null, "col {idx}");
            }
            assert!(row.get_ref(99).is_err());
        }
        drop(qr);

        let mut extra_qr = conn
            .query_refs(
                "SELECT B'10'::bit(2), '{\"k\":1}'::json FROM generate_series(1, 2)",
                &[],
            )
            .await?;
        let mut count = 0usize;
        while let Some(row) = extra_qr.next().await? {
            assert_eq!(row.get_ref(0)?, ValueRef::Str("10"));
            assert!(!row.get_ref(1)?.is_null());
            count += 1;
        }
        assert_eq!(count, 2);
        drop(extra_qr);

        let mut xml_qr = conn.query_refs("SELECT '<a>b</a>'::xml AS x", &[]).await?;
        if let Some(row) = xml_qr.next().await? {
            assert!(matches!(
                row.get_ref(0),
                Err(Error::UnsupportedColumnType { .. })
            ));
        }
        drop(xml_qr);

        let mut div_qr = conn
            .query_refs("SELECT 1 / (g - 2) FROM generate_series(1, 5) g", &[])
            .await?;
        let mut saw_err = false;
        loop {
            match div_qr.next().await {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    saw_err = true;
                    break;
                }
            }
        }
        assert!(saw_err);
        drop(div_qr);

        conn.close().await?;
        Ok(())
    }
}
