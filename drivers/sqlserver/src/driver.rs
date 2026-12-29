use crate::metadata;
use crate::results::{SqlServerColKind, SqlServerQueryResult, tiberius_to_data_type};
use file_type::FileType;
use futures_util::TryStreamExt;
use rsql_driver::{
    BoxFuture, ColumnInfo, DynConnectionRef, DynTransaction, Error, Metadata, Result, ResultSchema,
    Statement, Transaction, TypedConnection, TypedDriver, TypedTransaction, ValueRef,
    convert_to_at_placeholders, validate_savepoint_name,
};
use sqlparser::dialect::{Dialect, MsSqlDialect};
use std::collections::HashMap;
use std::sync::Arc;
use tiberius::{AuthMethod, Client, Config, EncryptionLevel, Query};
use tokio::net::TcpStream;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};
use url::Url;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "sqlserver"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        let password = parsed_url.password().map(ToString::to_string);
        Connection::new(url, password).await
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

#[derive(Debug)]
pub struct Connection {
    url: String,
    client: Client<Compat<TcpStream>>,
    dirty: bool,
}

/// Driver-native SQL Server transaction using T-SQL `BEGIN TRANSACTION` / `COMMIT TRANSACTION` /
/// `ROLLBACK TRANSACTION` / `SAVE TRANSACTION`.
///
/// Dropping a [`SqlServerTransaction`] without calling [`commit`](TypedTransaction::commit) or
/// [`rollback`](TypedTransaction::rollback) marks the parent [`Connection`] dirty so
/// [`TypedConnection::reset`] (and [`PooledConnection`](rsql_driver::PooledConnection)) rolls back
/// via `IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION` before reuse.
#[derive(Debug)]
pub struct SqlServerTransaction<'c> {
    connection: &'c mut Connection,
    finished: bool,
}

impl Drop for SqlServerTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.connection.dirty = true;
        }
    }
}

impl TypedTransaction for SqlServerTransaction<'_> {
    type QueryResult<'t>
        = SqlServerQueryResult<'t>
    where
        Self: 't;

    async fn execute_refs<'t, 'p>(
        &'t mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        't: 'p,
    {
        self.connection.execute_refs(sql, params).await
    }

    async fn query_refs<'t, 'p>(
        &'t mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'t>>
    where
        't: 'p,
    {
        self.connection.query_refs(sql, params).await
    }

    async fn prepare<'t, 'p>(&'t mut self, sql: &'p str) -> Result<Statement>
    where
        't: 'p,
    {
        self.connection.prepare(sql).await
    }

    async fn execute_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        't: 'p,
    {
        self.connection.execute_prepared_refs(stmt, params).await
    }

    async fn query_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'t>>
    where
        't: 'p,
    {
        self.connection.query_prepared_refs(stmt, params).await
    }

    async fn savepoint<'t, 'p>(&'t mut self, name: &'p str) -> Result<()>
    where
        't: 'p,
    {
        validate_savepoint_name(name)?;
        self.connection
            .exec_simple(&format!("SAVE TRANSACTION {name}"))
            .await
    }

    fn release_savepoint<'t, 'p>(
        &'t mut self,
        name: &'p str,
    ) -> impl Future<Output = Result<()>> + Send
    where
        't: 'p,
    {
        // T-SQL does not have a `RELEASE SAVEPOINT` statement; savepoints are released with the
        // enclosing transaction.
        std::future::ready(validate_savepoint_name(name))
    }

    async fn rollback_to_savepoint<'t, 'p>(&'t mut self, name: &'p str) -> Result<()>
    where
        't: 'p,
    {
        validate_savepoint_name(name)?;
        self.connection
            .exec_simple(&format!("ROLLBACK TRANSACTION {name}"))
            .await
    }

    async fn commit(mut self) -> Result<()> {
        self.finished = true;
        if let Err(err) = self.connection.exec_simple("COMMIT TRANSACTION").await {
            self.connection.dirty = true;
            return Err(err);
        }
        Ok(())
    }

    async fn rollback(mut self) -> Result<()> {
        self.finished = true;
        if let Err(err) = self
            .connection
            .exec_simple("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")
            .await
        {
            self.connection.dirty = true;
            return Err(err);
        }
        Ok(())
    }
}

impl Connection {
    pub(crate) async fn new(url: &str, password: Option<String>) -> Result<Self> {
        let parsed_url = Url::parse(url)?;
        let mut params: HashMap<String, String> = parsed_url
            .query_pairs()
            .map(|(key, value)| (key.to_ascii_lowercase(), value.into_owned()))
            .collect();

        let mut host = parsed_url.host_str().unwrap_or("localhost").to_string();
        let mut port = parsed_url.port().unwrap_or(1433);
        let mut database = parsed_url.path().replace('/', "");
        let mut username = parsed_url.username().to_string();
        let mut password = password;

        if let Some(server) = take_first(&mut params, &["server"]) {
            let (server_host, server_port) = parse_server(&server);
            host = server_host;
            if let Some(server_port) = server_port {
                port = server_port;
            }
        }
        if let Some(database_param) = take_first(&mut params, &["database"]) {
            database = database_param;
        }
        if let Some(user_param) = take_first(&mut params, &["uid", "username", "user", "user id"]) {
            username = user_param;
        }
        if let Some(password_param) = take_first(&mut params, &["password", "pwd"]) {
            password = Some(password_param);
        }

        let integrated_security = take_first(&mut params, &["integratedsecurity"])
            .map(|value| parse_bool(&value, "IntegratedSecurity"))
            .transpose()?
            .unwrap_or(false);
        let trust_server_certificate = take_first(&mut params, &["trustservercertificate"])
            .map(|value| parse_bool(&value, "TrustServerCertificate"))
            .transpose()?
            .unwrap_or(false);
        let trust_server_certificate_ca = take_first(&mut params, &["trustservercertificateca"]);
        let encrypt = take_first(&mut params, &["encrypt"]);
        let legacy_encryption = take_first(&mut params, &["encryption"]);
        let application_name = take_first(&mut params, &["application name", "applicationname"]);

        if trust_server_certificate && trust_server_certificate_ca.is_some() {
            return Err(Error::invalid_url(
                "TrustServerCertificate and TrustServerCertificateCA are mutually exclusive",
            ));
        }

        let mut config = Config::new();
        config.host(&host);
        config.port(port);

        if !database.is_empty() {
            config.database(database);
        }

        if integrated_security {
            #[cfg(windows)]
            {
                config.authentication(AuthMethod::Integrated);
            }
            #[cfg(not(windows))]
            {
                return Err(Error::invalid_url(
                    "IntegratedSecurity is only supported on Windows builds",
                ));
            }
        } else if !username.is_empty() {
            config.authentication(AuthMethod::sql_server(
                &username,
                password.as_deref().unwrap_or(""),
            ));
        }

        if trust_server_certificate {
            config.trust_cert();
        } else if let Some(ca_path) = trust_server_certificate_ca {
            config.trust_cert_ca(ca_path);
        }

        let encryption_level = if let Some(value) = encrypt {
            parse_encrypt(&value)?
        } else if let Some(value) = legacy_encryption {
            parse_legacy_encryption(&value)?
        } else {
            EncryptionLevel::Required
        };
        config.encryption(encryption_level);

        if let Some(name) = application_name {
            config.application_name(name);
        }

        let tcp = TcpStream::connect(config.get_addr()).await?;
        tcp.set_nodelay(true)?;

        let client = Client::connect(config, tcp.compat_write())
            .await
            .map_err(|error| Error::io(error.to_string()))?;
        let connection = Self {
            url: url.to_string(),
            client,
            dirty: false,
        };

        Ok(connection)
    }

    async fn exec_simple(&mut self, sql: &str) -> Result<()> {
        let mut stream = self
            .client
            .simple_query(sql)
            .await
            .map_err(|error| Error::io(error.to_string()))?;
        while stream
            .try_next()
            .await
            .map_err(|error| Error::io(error.to_string()))?
            .is_some()
        {}
        Ok(())
    }

    /// Starts a zero-boxing driver-native [`SqlServerTransaction`] (`BEGIN TRANSACTION`).
    ///
    /// # Errors
    /// Returns an error if executing `BEGIN TRANSACTION` fails.
    pub async fn begin_transaction(&mut self) -> Result<SqlServerTransaction<'_>> {
        self.exec_simple("BEGIN TRANSACTION").await?;
        Ok(SqlServerTransaction {
            connection: self,
            finished: false,
        })
    }
}

fn take_first(params: &mut HashMap<String, String>, keys: &[&str]) -> Option<String> {
    let mut found = None;
    for key in keys {
        if let Some(value) = params.remove(*key)
            && found.is_none()
        {
            found = Some(value);
        }
    }
    found
}

fn parse_bool(value: &str, name: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "yes" => Ok(true),
        "false" | "no" => Ok(false),
        other => Err(Error::invalid_url(format!(
            "invalid value '{other}' for {name}; expected true, false, yes, or no"
        ))),
    }
}

fn parse_encrypt(value: &str) -> Result<EncryptionLevel> {
    if value.eq_ignore_ascii_case("DANGER_PLAINTEXT") {
        return Ok(EncryptionLevel::NotSupported);
    }
    Ok(if parse_bool(value, "encrypt")? {
        EncryptionLevel::Required
    } else {
        EncryptionLevel::Off
    })
}

fn parse_legacy_encryption(value: &str) -> Result<EncryptionLevel> {
    match value.to_ascii_lowercase().as_str() {
        "off" => Ok(EncryptionLevel::Off),
        "on" => Ok(EncryptionLevel::On),
        "not_supported" => Ok(EncryptionLevel::NotSupported),
        "required" => Ok(EncryptionLevel::Required),
        other => Err(Error::invalid_url(format!(
            "invalid value '{other}' for encryption; expected off, on, not_supported, or required"
        ))),
    }
}

fn parse_server(server: &str) -> (String, Option<u16>) {
    let trimmed = server.strip_prefix("tcp:").unwrap_or(server);
    if let Some((host, port)) = trimmed.rsplit_once(',')
        && let Ok(port) = port.trim().parse::<u16>()
    {
        return (host.trim().to_string(), Some(port));
    }
    (trimmed.to_string(), None)
}

impl TypedConnection for Connection {
    type QueryResult<'c> = SqlServerQueryResult<'c>;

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
        let sql = convert_to_at_placeholders(sql);
        let mut query = Query::new(sql);
        for value in params {
            bind_tiberius_value(&mut query, value)?;
        }
        let result = query
            .execute(&mut self.client)
            .await
            .map_err(|error| Error::io(error.to_string()))?;
        let rows = result.rows_affected().first().copied().unwrap_or_default();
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
        let sql = convert_to_at_placeholders(sql);
        let mut query = Query::new(sql);
        for value in params {
            bind_tiberius_value(&mut query, value)?;
        }
        let mut query_stream = query
            .query(&mut self.client)
            .await
            .map_err(|error| Error::io(error.to_string()))?;

        let (schema, col_kinds) = match query_stream
            .columns()
            .await
            .map_err(|error| Error::io(error.to_string()))?
        {
            Some(columns) => {
                let mut col_infos = Vec::with_capacity(columns.len());
                let mut kinds = Vec::with_capacity(columns.len());
                for col in columns {
                    let col_type = col.column_type();
                    col_infos.push(ColumnInfo::with_type(
                        col.name(),
                        tiberius_to_data_type(col_type),
                        format!("{col_type:?}"),
                        None,
                    ));
                    kinds.push(SqlServerColKind::from_column_type(col_type));
                }
                (ResultSchema::new(col_infos), Arc::from(kinds))
            }
            None => (ResultSchema::empty(), Arc::from([])),
        };

        Ok(SqlServerQueryResult::new(schema, col_kinds, query_stream))
    }

    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        Box::pin(async move {
            let tx = self.begin_transaction().await?;
            Ok(Box::new(DynTransaction::new(tx)) as Box<dyn Transaction + 'c>)
        })
    }

    fn is_dirty(&self) -> bool {
        self.dirty
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    async fn reset(&mut self) -> Result<()> {
        self.exec_simple("IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION")
            .await?;
        self.dirty = false;
        Ok(())
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = metadata::get_metadata(&mut DynConnectionRef(self)).await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(MsSqlDialect {})
    }
}

fn bind_tiberius_value<'p>(query: &mut Query<'p>, value: &'p ValueRef<'p>) -> Result<()> {
    match value {
        ValueRef::Null => query.bind(Option::<&str>::None),
        ValueRef::Bool(v) => query.bind(*v),
        ValueRef::I8(v) => query.bind(i16::from(*v)),
        ValueRef::I16(v) => query.bind(*v),
        ValueRef::I32(v) => query.bind(*v),
        ValueRef::I64(v) => query.bind(*v),
        ValueRef::U8(v) => query.bind(*v),
        ValueRef::U16(v) => query.bind(i32::from(*v)),
        ValueRef::U32(v) => query.bind(i64::from(*v)),
        ValueRef::U64(v) => {
            let signed = i64::try_from(*v).map_err(|error| {
                Error::conversion(format!(
                    "u64 parameter {v} exceeds SQL Server BIGINT range: {error}"
                ))
            })?;
            query.bind(signed);
        }
        ValueRef::F32(v) => query.bind(*v),
        ValueRef::F64(v) => query.bind(*v),
        ValueRef::Str(v) | ValueRef::Json(v) => query.bind(*v),
        ValueRef::Bytes(v) => query.bind(*v),
        ValueRef::Decimal(v) => query.bind(*v),
        ValueRef::Date(v) => {
            if let Some(date) = chrono::NaiveDate::from_ymd_opt(
                i32::from(v.year()),
                u32::from(v.month().cast_unsigned()),
                u32::from(v.day().cast_unsigned()),
            ) {
                query.bind(date);
            } else {
                query.bind(v.to_string());
            }
        }
        ValueRef::Time(v) => {
            if let Some(time) = chrono::NaiveTime::from_hms_nano_opt(
                u32::from(v.hour().cast_unsigned()),
                u32::from(v.minute().cast_unsigned()),
                u32::from(v.second().cast_unsigned()),
                v.subsec_nanosecond().cast_unsigned(),
            ) {
                query.bind(time);
            } else {
                query.bind(v.to_string());
            }
        }
        ValueRef::DateTime(v) => {
            if let (Some(date), Some(time)) = (
                chrono::NaiveDate::from_ymd_opt(
                    i32::from(v.year()),
                    u32::from(v.month().cast_unsigned()),
                    u32::from(v.day().cast_unsigned()),
                ),
                chrono::NaiveTime::from_hms_nano_opt(
                    u32::from(v.hour().cast_unsigned()),
                    u32::from(v.minute().cast_unsigned()),
                    u32::from(v.second().cast_unsigned()),
                    v.subsec_nanosecond().cast_unsigned(),
                ),
            ) {
                query.bind(chrono::NaiveDateTime::new(date, time));
            } else {
                query.bind(v.to_string());
            }
        }
        ValueRef::Timestamp(ts) => {
            if let Some(utc) = chrono::DateTime::<chrono::Utc>::from_timestamp(
                ts.as_second(),
                ts.subsec_nanosecond().cast_unsigned(),
            ) {
                query.bind(utc.fixed_offset());
            } else {
                query.bind(ts.to_string());
            }
        }
        ValueRef::Uuid(v) => query.bind(*v),
        _ => query.bind(value.to_string()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{Driver as DynDriverTrait, ErrorKind, Value};
    use tokio::net::TcpListener;

    #[test]
    fn test_driver_identifier_and_file_type() {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "sqlserver");
        assert_eq!(DynDriverTrait::identifier(&driver), "sqlserver");
        assert_eq!(format!("{driver:?}"), "Driver");
        let ft = FileType::from_bytes(b"hello world");
        assert!(!TypedDriver::supports_file_type(&driver, ft));
        assert!(!DynDriverTrait::supports_file_type(&driver, ft));
    }

    #[test]
    fn test_take_first() {
        let mut map = HashMap::from([
            ("user".to_string(), "alice".to_string()),
            ("uid".to_string(), "bob".to_string()),
            ("other".to_string(), "keep".to_string()),
        ]);
        assert_eq!(
            take_first(&mut map, &["uid", "user"]),
            Some("bob".to_string())
        );
        assert!(!map.contains_key("uid"));
        assert!(!map.contains_key("user"));
        assert_eq!(map.get("other").map(String::as_str), Some("keep"));
        assert_eq!(take_first(&mut map, &["missing"]), None);
    }

    #[test]
    fn test_parse_bool_and_encrypt() -> Result<()> {
        assert!(parse_bool("true", "flag")?);
        assert!(parse_bool("TRUE", "flag")?);
        assert!(parse_bool("yes", "flag")?);
        assert!(!parse_bool("false", "flag")?);
        assert!(!parse_bool("NO", "flag")?);
        assert!(matches!(
            parse_bool("maybe", "flag").map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));

        assert!(matches!(
            parse_encrypt("DANGER_PLAINTEXT")?,
            EncryptionLevel::NotSupported
        ));
        assert!(matches!(
            parse_encrypt("danger_plaintext")?,
            EncryptionLevel::NotSupported
        ));
        assert!(matches!(parse_encrypt("true")?, EncryptionLevel::Required));
        assert!(matches!(parse_encrypt("false")?, EncryptionLevel::Off));
        assert!(matches!(
            parse_encrypt("bogus").map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        Ok(())
    }

    #[test]
    fn test_parse_legacy_encryption_and_server() -> Result<()> {
        assert!(matches!(
            parse_legacy_encryption("off")?,
            EncryptionLevel::Off
        ));
        assert!(matches!(
            parse_legacy_encryption("ON")?,
            EncryptionLevel::On
        ));
        assert!(matches!(
            parse_legacy_encryption("not_supported")?,
            EncryptionLevel::NotSupported
        ));
        assert!(matches!(
            parse_legacy_encryption("required")?,
            EncryptionLevel::Required
        ));
        assert!(matches!(
            parse_legacy_encryption("bogus").map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));

        assert_eq!(
            parse_server("tcp:db.example.com,1434"),
            ("db.example.com".to_string(), Some(1434))
        );
        assert_eq!(
            parse_server("db.example.com, 1435"),
            ("db.example.com".to_string(), Some(1435))
        );
        assert_eq!(
            parse_server("tcp:db.example.com"),
            ("db.example.com".to_string(), None)
        );
        assert_eq!(
            parse_server("db.example.com,notaport"),
            ("db.example.com,notaport".to_string(), None)
        );
        Ok(())
    }

    #[test]
    fn test_bind_tiberius_value_all_variants() -> Result<()> {
        let bytes = [1u8, 2, 3];
        let array_items = [Value::I32(1), Value::I32(2)];
        let params = [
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
            ValueRef::Json(r#"{"k":1}"#),
            ValueRef::Bytes(&bytes),
            ValueRef::Decimal(rust_decimal::Decimal::new(1234, 2)),
            ValueRef::Date(jiff::civil::date(2024, 6, 15)),
            ValueRef::Time(jiff::civil::time(12, 34, 56, 789_000_000)),
            ValueRef::DateTime(jiff::civil::datetime(2024, 6, 15, 12, 34, 56, 789_000_000)),
            ValueRef::Uuid(uuid::Uuid::nil()),
            ValueRef::Array(&array_items),
        ];
        let mut query = Query::new("SELECT @P1");
        for value in &params {
            bind_tiberius_value(&mut query, value)?;
        }
        let overflow = ValueRef::U64(u64::MAX);
        assert!(matches!(
            bind_tiberius_value(&mut query, &overflow).map_err(Error::into_kind),
            Err(ErrorKind::ConversionError(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_connection_url_validation() {
        let driver = Driver;
        assert!(matches!(
            TypedDriver::connect(&driver, "not a url")
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            DynDriverTrait::connect(&driver, "not a url")
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new("not a url", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new(
                "sqlserver://localhost?TrustServerCertificate=true&TrustServerCertificateCA=/ca.pem",
                None
            )
            .await
            .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        #[cfg(not(windows))]
        assert!(matches!(
            Connection::new("sqlserver://localhost?IntegratedSecurity=true", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new("sqlserver://localhost?IntegratedSecurity=bad", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new("sqlserver://localhost?TrustServerCertificate=bad", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new("sqlserver://localhost?encrypt=bad", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
        assert!(matches!(
            Connection::new("sqlserver://localhost?encryption=bad", None)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::InvalidUrl(_))
        ));
    }

    #[tokio::test]
    async fn test_connection_handshake_failure() -> Result<()> {
        let driver = Driver;
        // Bind a local TCP listener that immediately drops accepted connections so
        // Connection::new executes config construction, TCP connect, nodelay, and handshake error.
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let port = listener.local_addr()?.port();
        let accept_task = tokio::spawn(async move {
            for _ in 0..3 {
                if let Ok((stream, _)) = listener.accept().await {
                    drop(stream);
                }
            }
        });

        let url1 = format!(
            "sqlserver://sa:pass@127.0.0.1:{port}/mydb?server=tcp:127.0.0.1,{port}&database=otherdb&uid=sa&pwd=secret&TrustServerCertificate=true&encrypt=DANGER_PLAINTEXT&application%20name=rsql"
        );
        assert!(matches!(
            TypedDriver::connect(&driver, &url1)
                .await
                .map_err(Error::into_kind),
            Err(ErrorKind::IoError(_))
        ));

        let url2 = format!(
            "sqlserver://127.0.0.1:{port}?TrustServerCertificateCA=/nonexistent/ca.pem&encryption=off&ApplicationName=rsql2"
        );
        assert!(matches!(
            Connection::new(&url2, None).await.map_err(Error::into_kind),
            Err(ErrorKind::IoError(_))
        ));

        let url3 = format!("sqlserver://127.0.0.1:{port}");
        assert!(matches!(
            Connection::new(&url3, None).await.map_err(Error::into_kind),
            Err(ErrorKind::IoError(_))
        ));

        drop(accept_task.await);
        Ok(())
    }
}
