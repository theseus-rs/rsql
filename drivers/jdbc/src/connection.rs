use crate::Options;
use crate::jdbc_type::JdbcType;
use crate::results::JdbcQueryResult;
use ristretto_vm::{ClassPath, ConfigurationBuilder, Reference, VM, Value as JavaValue};
use rsql_driver::{
    BoxFuture, DynTransaction, Error, Metadata, Result, StatementMetadata, Transaction,
    TypedConnection, TypedTransaction, ValueRef, default_match_statement, redact_url,
    validate_savepoint_name,
};
use sqlparser::ast::Statement;
use sqlparser::dialect::{
    BigQueryDialect, ClickHouseDialect, DatabricksDialect, Dialect, DuckDbDialect, GenericDialect,
    MsSqlDialect, MySqlDialect, PostgreSqlDialect, RedshiftSqlDialect, SQLiteDialect,
    SnowflakeDialect,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::{self, Display};
use std::future::Future;
use std::sync::{Arc, Mutex};

pub(crate) fn jdbc_error(error: impl Display) -> Error {
    Error::io(format!("JDBC: {error}"))
}

pub(crate) fn vm_error(error: ristretto_vm::Error) -> Error {
    if let ristretto_vm::Error::Throwable(value) = &error
        && let Ok(object) = value.as_object_ref()
    {
        let class_name = object.class().name();
        if let Ok(message) = object.value("detailMessage")
            && let Ok(message) = message.as_string()
        {
            return jdbc_error(format!("{class_name}: {message}"));
        }
        return jdbc_error(class_name);
    }
    jdbc_error(error)
}

fn throwable_is_unsupported_large_update(error: &ristretto_vm::Error) -> bool {
    let ristretto_vm::Error::Throwable(value) = error else {
        return false;
    };
    let Ok(object) = value.as_object_ref() else {
        return false;
    };
    let mut current = Some(Arc::clone(object.class()));
    drop(object);
    while let Some(class) = current {
        let name = class.name();
        if matches!(
            name,
            "java/lang/UnsupportedOperationException"
                | "java.lang.UnsupportedOperationException"
                | "java/sql/SQLFeatureNotSupportedException"
                | "java.sql.SQLFeatureNotSupportedException"
                | "java/lang/AbstractMethodError"
                | "java.lang.AbstractMethodError"
        ) {
            return true;
        }
        current = class.parent().ok().flatten();
    }
    false
}

fn is_benign_autocommit_rollback_error(error: &Error) -> bool {
    let lower = error.to_string().to_ascii_lowercase();
    lower.contains("no transaction is active")
        || lower.contains("cannot rollback - no transaction")
        || lower.contains("not in a transaction")
        || lower.contains("no corresponding begin")
        || lower.contains("autocommit")
        || lower.contains("auto-commit")
}

pub(crate) fn redact_jdbc_error(error: &Error, raw_url: &str, jdbc_url: &str) -> Error {
    let msg = error.to_string();
    let mut sanitized = msg;
    if !raw_url.is_empty() && sanitized.contains(raw_url) {
        sanitized = sanitized.replace(raw_url, &redact_url(raw_url));
    }
    if !jdbc_url.is_empty() && sanitized.contains(jdbc_url) {
        sanitized = sanitized.replace(jdbc_url, &redact_url(jdbc_url));
    }
    Error::io(sanitized)
}

fn starts_dollar_quote_tag(bytes: &[u8], start: usize) -> bool {
    if bytes.get(start) != Some(&b'$') {
        return false;
    }
    if bytes.get(start + 1) == Some(&b'$') {
        return true;
    }
    let mut j = start + 1;
    while let Some(&b) = bytes.get(j) {
        if b == b'$' {
            return j > start + 1;
        }
        if b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80 {
            j += 1;
        } else {
            return false;
        }
    }
    false
}

fn scan_h2_word(bytes: &[u8], start: usize) -> Option<usize> {
    let mut end = start + 1;
    while bytes
        .get(end)
        .is_some_and(|&ch| ch.is_ascii_alphanumeric() || ch == b'_' || ch >= 0x80)
    {
        end += 1;
    }
    let word = bytes.get(start..end)?;
    // Reject PostgreSQL `E'...'` / `e'...'` escape strings: PostgreSqlDialect treats `\'` as an
    // escaped quote inside `E'...'`, whereas H2 does not, creating a quote-boundary differential.
    if word.eq_ignore_ascii_case(b"e") && bytes.get(end) == Some(&b'\'') {
        return None;
    }
    // Reject Unicode string literals (`U&'...'`) and Unicode delimited identifiers (`U&"..."`),
    // which create escape and identifier-name differentials between H2 and PostgreSqlDialect.
    if word.eq_ignore_ascii_case(b"u") && matches!(bytes.get(end..end + 2), Some(b"&'" | b"&\"")) {
        return None;
    }
    Some(end)
}

fn is_h2_read_only_lexically_safe(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut saw_semicolon = false;
    while let Some(&b) = bytes.get(i) {
        match b {
            b' ' | b'\t' | b'\r' | b'\n' => {
                i += 1;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i += 2;
                while let Some(&c) = bytes.get(i) {
                    i += 1;
                    if c == b'\n' {
                        break;
                    }
                    if c == b'\r' {
                        if bytes.get(i) == Some(&b'\n') {
                            i += 1;
                            break;
                        }
                        return false;
                    }
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                let mut closed = false;
                while i + 1 < bytes.len() {
                    if bytes.get(i..i + 2) == Some(b"/*") {
                        return false;
                    }
                    if bytes.get(i..i + 2) == Some(b"*/") {
                        i += 2;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return false;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                // H2 treats `//` as a line comment whereas PostgreSqlDialect parses `-//` as a
                // custom operator; fail closed to prevent read-only bypass differentials.
                return false;
            }
            b'$' => {
                if saw_semicolon || starts_dollar_quote_tag(bytes, i) {
                    return false;
                }
                i += 1;
            }
            b'`' | b'[' => {
                // H2 in MySQL/MSSQLServer compatibility modes treats backticks and `[...]` as
                // delimited identifiers while PostgreSqlDialect parses them as custom operators
                // or array subscripts; fail closed to prevent quote-boundary differentials.
                return false;
            }
            b';' => {
                if saw_semicolon {
                    return false;
                }
                saw_semicolon = true;
                i += 1;
            }
            b'\'' | b'"' => {
                if saw_semicolon {
                    return false;
                }
                let quote = b;
                i += 1;
                let mut closed = false;
                while let Some(&c) = bytes.get(i) {
                    i += 1;
                    if c == quote {
                        if bytes.get(i) == Some(&quote) {
                            i += 1;
                        } else {
                            closed = true;
                            break;
                        }
                    }
                }
                if !closed {
                    return false;
                }
            }
            c if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 => {
                if saw_semicolon {
                    return false;
                }
                let Some(next_i) = scan_h2_word(bytes, i) else {
                    return false;
                };
                i = next_i;
            }
            _ => {
                if saw_semicolon {
                    return false;
                }
                i += 1;
            }
        }
    }
    true
}

pub(crate) fn is_h2_read_only_sql(sql: &str) -> bool {
    is_h2_read_only_lexically_safe(sql) && rsql_driver::is_read_only_sql(&PostgreSqlDialect {}, sql)
}

type MethodTable = HashMap<Box<str>, HashMap<&'static str, Arc<str>>>;

/// Per-connection cache mapping `(concrete_class_name, method_sig)` to the declaring class name.
///
/// Eliminates repeated signature parsing and class-hierarchy walks on hot JDBC call paths.
#[derive(Clone, Debug, Default)]
pub(crate) struct MethodCache {
    entries: Arc<Mutex<MethodTable>>,
}

impl MethodCache {
    /// Resolves and caches the declaring class name for `method` on `object`'s concrete class.
    pub(crate) fn resolve(&self, object: &JavaValue, method: &'static str) -> Result<Arc<str>> {
        let concrete_name = {
            let object_ref = object.as_object_ref().map_err(jdbc_error)?;
            let concrete_name = object_ref.class().name();
            let guard = self
                .entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(declaring) = guard
                .get(concrete_name)
                .and_then(|methods| methods.get(method))
            {
                return Ok(Arc::clone(declaring));
            }
            drop(guard);
            Box::<str>::from(concrete_name)
        };
        let declaring = resolve_declaring_class(object, method)?;
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .entry(concrete_name)
            .or_default()
            .insert(method, Arc::clone(&declaring));
        drop(guard);
        Ok(declaring)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConnectionState {
    Clean,
    Dirty,
    Closed,
}

/// A JDBC connection and its embedded JVM.
pub struct Connection {
    url: String,
    jdbc_url: String,
    is_h2: bool,
    is_sqlite: bool,
    supports_large_update: Option<bool>,
    state: ConnectionState,
    pub(crate) vm: Arc<VM>,
    pub(crate) inner: JavaValue,
    pub(crate) method_cache: MethodCache,
    pub(crate) pending_close: Arc<Mutex<Vec<JavaValue>>>,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .field("is_h2", &self.is_h2)
            .field("is_sqlite", &self.is_sqlite)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// Driver-native JDBC transaction backed by `java.sql.Connection::setAutoCommit(false)`.
///
/// Dropping a [`JdbcTransaction`] without calling [`commit`](TypedTransaction::commit) or
/// [`rollback`](TypedTransaction::rollback) synchronously marks the parent [`Connection`] dirty so
/// pools roll back and restore autocommit mode via [`TypedConnection::reset`] (or evict it).
pub struct JdbcTransaction<'c> {
    connection: &'c mut Connection,
    savepoints: Vec<(String, JavaValue)>,
    finished: bool,
}

impl fmt::Debug for JdbcTransaction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JdbcTransaction")
            .field("finished", &self.finished)
            .field("savepoint_depth", &self.savepoints.len())
            .finish_non_exhaustive()
    }
}

impl JdbcTransaction<'_> {
    const fn mark_finished(&mut self) {
        self.finished = true;
    }
}

impl Drop for JdbcTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.connection.mark_dirty();
        }
    }
}

impl TypedTransaction for JdbcTransaction<'_> {
    type QueryResult<'t>
        = JdbcQueryResult<'t>
    where
        Self: 't;

    fn execute_refs<'t, 'p>(
        &'t mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<u64>> + Send
    where
        't: 'p,
    {
        self.connection.execute_refs(sql, params)
    }

    fn query_refs<'t, 'p>(
        &'t mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<Self::QueryResult<'t>>> + Send
    where
        't: 'p,
    {
        self.connection.query_refs(sql, params)
    }

    fn savepoint<'t, 'p>(&'t mut self, name: &'p str) -> impl Future<Output = Result<()>> + Send
    where
        't: 'p,
    {
        local_future(async move {
            validate_savepoint_name(name)?;
            self.connection.drain_pending_close().await;
            let sp_name = java_string(&self.connection.vm, name).await?;
            let sp = invoke_cached(
                &self.connection.vm,
                &self.connection.method_cache,
                &self.connection.inner,
                "setSavepoint(Ljava/lang/String;)Ljava/sql/Savepoint;",
                &[sp_name],
            )
            .await?;
            self.savepoints.push((name.to_string(), sp));
            Ok(())
        })
    }

    fn release_savepoint<'t, 'p>(
        &'t mut self,
        name: &'p str,
    ) -> impl Future<Output = Result<()>> + Send
    where
        't: 'p,
    {
        local_future(async move {
            validate_savepoint_name(name)?;
            self.connection.drain_pending_close().await;
            let Some(pos) = self.savepoints.iter().rposition(|(n, _)| n == name) else {
                return Err(Error::query(format!("JDBC savepoint '{name}' not found")));
            };
            let sp = self
                .savepoints
                .get(pos)
                .map(|(_, sp)| sp.clone())
                .ok_or_else(|| Error::query(format!("JDBC savepoint '{name}' not found")))?;
            invoke_cached(
                &self.connection.vm,
                &self.connection.method_cache,
                &self.connection.inner,
                "releaseSavepoint(Ljava/sql/Savepoint;)V",
                &[sp],
            )
            .await?;
            self.savepoints.truncate(pos);
            Ok(())
        })
    }

    fn rollback_to_savepoint<'t, 'p>(
        &'t mut self,
        name: &'p str,
    ) -> impl Future<Output = Result<()>> + Send
    where
        't: 'p,
    {
        local_future(async move {
            validate_savepoint_name(name)?;
            self.connection.drain_pending_close().await;
            let Some(pos) = self.savepoints.iter().rposition(|(n, _)| n == name) else {
                return Err(Error::query(format!("JDBC savepoint '{name}' not found")));
            };
            let sp = self
                .savepoints
                .get(pos)
                .map(|(_, sp)| sp.clone())
                .ok_or_else(|| Error::query(format!("JDBC savepoint '{name}' not found")))?;
            invoke_cached(
                &self.connection.vm,
                &self.connection.method_cache,
                &self.connection.inner,
                "rollback(Ljava/sql/Savepoint;)V",
                &[sp],
            )
            .await?;
            self.savepoints.truncate(pos + 1);
            Ok(())
        })
    }

    fn commit(mut self) -> impl Future<Output = Result<()>> + Send {
        local_future(async move {
            self.connection.drain_pending_close().await;
            let commit_res = invoke_cached(
                &self.connection.vm,
                &self.connection.method_cache,
                &self.connection.inner,
                "commit()V",
                &[],
            )
            .await;
            if let Err(err) = commit_res {
                self.connection.mark_dirty();
                self.mark_finished();
                return Err(err);
            }
            if let Err(err) = invoke_cached(
                &self.connection.vm,
                &self.connection.method_cache,
                &self.connection.inner,
                "setAutoCommit(Z)V",
                &[JavaValue::Int(1)],
            )
            .await
            {
                self.connection.mark_dirty();
                self.mark_finished();
                return Err(err);
            }
            self.mark_finished();
            Ok(())
        })
    }

    fn rollback(mut self) -> impl Future<Output = Result<()>> + Send {
        local_future(async move {
            self.connection.drain_pending_close().await;
            let rollback_res = invoke_cached(
                &self.connection.vm,
                &self.connection.method_cache,
                &self.connection.inner,
                "rollback()V",
                &[],
            )
            .await;
            if let Err(err) = rollback_res {
                self.connection.mark_dirty();
                self.mark_finished();
                return Err(err);
            }
            if let Err(err) = invoke_cached(
                &self.connection.vm,
                &self.connection.method_cache,
                &self.connection.inner,
                "setAutoCommit(Z)V",
                &[JavaValue::Int(1)],
            )
            .await
            {
                self.connection.mark_dirty();
                self.mark_finished();
                return Err(err);
            }
            self.mark_finished();
            Ok(())
        })
    }
}

impl Connection {
    /// Connect using explicit options (also used by database-specific wrappers).
    ///
    /// # Errors
    /// Returns an error if JVM initialization, driver loading, or connection fails.
    pub async fn new(url: &str, options: Options) -> Result<Self> {
        local_future(Self::connect(url, options)).await
    }

    async fn java_is_closed(&self) -> Result<bool> {
        invoke_cached(
            &self.vm,
            &self.method_cache,
            &self.inner,
            "isClosed()Z",
            &[],
        )
        .await?
        .as_bool()
        .map_err(jdbc_error)
    }

    /// Returns whether the underlying JDBC connection is closed.
    ///
    /// # Errors
    /// Returns an error if the JVM cannot determine the connection state.
    pub async fn is_closed(&self) -> Result<bool> {
        local_future(async {
            if self.state == ConnectionState::Closed {
                return Ok(true);
            }
            self.java_is_closed().await
        })
        .await
    }

    /// Starts a driver-native [`JdbcTransaction`] via `java.sql.Connection::setAutoCommit(false)`.
    ///
    /// # Errors
    /// Returns an error if the connection is closed or `setAutoCommit(false)` fails.
    pub async fn begin_transaction(&mut self) -> Result<JdbcTransaction<'_>> {
        local_future(async move {
            self.drain_pending_close().await;
            if self.is_closed().await? {
                return Err(Error::connection("JDBC connection is closed"));
            }
            invoke_cached(
                &self.vm,
                &self.method_cache,
                &self.inner,
                "setAutoCommit(Z)V",
                &[JavaValue::Int(0)],
            )
            .await?;
            Ok(JdbcTransaction {
                connection: self,
                savepoints: Vec::new(),
                finished: false,
            })
        })
        .await
    }

    async fn connect(url: &str, options: Options) -> Result<Self> {
        crate::options::validate_h2_url_safety(&options.url, options.allow_unsafe_h2)?;
        #[cfg(not(target_family = "wasm"))]
        let mut classpath = crate::cache::driver_classpath(&options.dependencies).await?;
        #[cfg(target_family = "wasm")]
        let mut classpath = {
            if !options.dependencies.is_empty() {
                return Err(jdbc_error(
                    "Maven downloads are unavailable on WebAssembly; supply preloaded JARs with classpath",
                ));
            }
            Vec::new()
        };
        classpath.extend(options.classpath);
        let paths: Vec<String> = classpath
            .iter()
            .map(|path| {
                path.to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| jdbc_error("Classpath must be valid UTF-8"))
            })
            .collect::<Result<_>>()?;
        let mut configuration = ConfigurationBuilder::new();
        if options.enable_native_access {
            configuration =
                configuration.add_runtime_argument("--enable-native-access=ALL-UNNAMED");
        }
        if !paths.is_empty() {
            configuration = configuration.class_path(ClassPath::from(paths.as_slice()));
        }
        let vm = VM::new(configuration.build().map_err(jdbc_error)?)
            .await
            .map_err(vm_error)?;
        let method_cache = MethodCache::default();
        let jdbc_url = java_string(&vm, &options.url).await?;
        let properties = vm
            .object("java.util.Properties", "", &[] as &[JavaValue])
            .await
            .map_err(vm_error)?;
        let connection = if let Some(driver) = options.driver {
            let driver = vm
                .object(driver, "", &[] as &[JavaValue])
                .await
                .map_err(|err| redact_jdbc_error(&vm_error(err), url, &options.url))?;
            invoke_cached(
                &vm,
                &method_cache,
                &driver,
                "connect(Ljava/lang/String;Ljava/util/Properties;)Ljava/sql/Connection;",
                &[jdbc_url, properties],
            )
            .await
            .map_err(|err| redact_jdbc_error(&err, url, &options.url))?
        } else {
            vm.try_invoke(
                "java.sql.DriverManager",
                "getConnection(Ljava/lang/String;Ljava/util/Properties;)Ljava/sql/Connection;",
                &[jdbc_url, properties],
            )
            .await
            .map_err(|err| redact_jdbc_error(&vm_error(err), url, &options.url))?
        };
        if connection.is_null() {
            return Err(jdbc_error("Driver does not accept the JDBC URL"));
        }
        let lower_jdbc = options.url.to_ascii_lowercase();
        Ok(Self {
            url: url.into(),
            is_h2: lower_jdbc.starts_with("jdbc:h2:"),
            is_sqlite: lower_jdbc.starts_with("jdbc:sqlite:"),
            supports_large_update: None,
            jdbc_url: options.url,
            state: ConnectionState::Clean,
            vm,
            inner: connection,
            method_cache,
            pending_close: Arc::new(Mutex::new(Vec::new())),
        })
    }

    async fn is_valid(&self, timeout_secs: i32) -> Result<bool> {
        if self.is_closed().await? {
            return Ok(false);
        }
        invoke_cached(
            &self.vm,
            &self.method_cache,
            &self.inner,
            "isValid(I)Z",
            &[JavaValue::Int(timeout_secs)],
        )
        .await?
        .as_bool()
        .map_err(jdbc_error)
    }

    async fn drain_pending_close(&self) {
        let to_close = {
            let mut pending = self
                .pending_close
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if pending.is_empty() {
                return;
            }
            std::mem::take(&mut *pending)
        };
        for handle in to_close {
            drop(invoke_cached(&self.vm, &self.method_cache, &handle, "close()V", &[]).await);
        }
    }

    async fn prepare_statement(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<JavaValue> {
        if self.is_closed().await? {
            return Err(jdbc_error("Connection is closed"));
        }
        let sql = java_string(&self.vm, sql).await?;
        let statement = invoke_cached(
            &self.vm,
            &self.method_cache,
            &self.inner,
            "prepareStatement(Ljava/lang/String;)Ljava/sql/PreparedStatement;",
            &[sql],
        )
        .await?;
        for (index, value) in params.iter().enumerate() {
            if let Err(error) = self
                .bind_ref(&statement, i32::try_from(index + 1)?, value)
                .await
            {
                drop(
                    invoke_cached(&self.vm, &self.method_cache, &statement, "close()V", &[]).await,
                );
                return Err(error);
            }
        }
        Ok(statement)
    }

    async fn bind_ref(
        &self,
        statement: &JavaValue,
        index: i32,
        value: &ValueRef<'_>,
    ) -> Result<()> {
        if let ValueRef::Array(values) = value
            && !self.is_h2
        {
            return crate::values::bind_array(
                &self.vm,
                &self.method_cache,
                &self.inner,
                statement,
                index,
                values,
            )
            .await;
        }
        let (method, java_value) = match value {
            ValueRef::Null => ("setNull(II)V", JavaValue::Int(JdbcType::Null as i32)),
            ValueRef::Bool(v) => ("setBoolean(IZ)V", JavaValue::Int(i32::from(*v))),
            ValueRef::I8(v) => ("setByte(IB)V", JavaValue::Int(i32::from(*v))),
            ValueRef::I16(v) => ("setShort(IS)V", JavaValue::Int(i32::from(*v))),
            ValueRef::I32(v) => ("setInt(II)V", JavaValue::Int(*v)),
            ValueRef::I64(v) => ("setLong(IJ)V", JavaValue::Long(*v)),
            ValueRef::U8(v) => ("setShort(IS)V", JavaValue::Int(i32::from(*v))),
            ValueRef::U16(v) => ("setInt(II)V", JavaValue::Int(i32::from(*v))),
            ValueRef::U32(v) => ("setLong(IJ)V", JavaValue::Long(i64::from(*v))),
            ValueRef::F32(v) => ("setFloat(IF)V", JavaValue::Float(*v)),
            ValueRef::F64(v) => ("setDouble(ID)V", JavaValue::Double(*v)),
            ValueRef::Str(text) => (
                "setString(ILjava/lang/String;)V",
                java_string(&self.vm, text).await?,
            ),
            ValueRef::Bytes(bytes) => (
                "setBytes(I[B)V",
                JavaValue::new_object(self.vm.garbage_collector(), Reference::from(bytes.to_vec())),
            ),
            ValueRef::Map(_) | ValueRef::Json(_) if !self.is_h2 => {
                return self.bind_other(statement, index, value).await;
            }
            // H2 interprets UTF-8 bytes as a JSON document, but strings as JSON strings.
            ValueRef::Json(raw) => (
                "setBytes(I[B)V",
                JavaValue::new_object(
                    self.vm.garbage_collector(),
                    Reference::from(raw.as_bytes().to_vec()),
                ),
            ),
            ValueRef::Map(_) => (
                "setBytes(I[B)V",
                JavaValue::new_object(
                    self.vm.garbage_collector(),
                    Reference::from(serde_json::to_vec(value).map_err(jdbc_error)?),
                ),
            ),
            // H2's setArray calls getArray, which converts LocalTime to lossy java.sql.Time.
            ValueRef::Array(_) | ValueRef::Date(_) | ValueRef::Time(_) | ValueRef::DateTime(_) => (
                "setObject(ILjava/lang/Object;)V",
                crate::values::boxed_value_ref(&self.vm, value).await?,
            ),
            ValueRef::Decimal(_) | ValueRef::I128(_) | ValueRef::U64(_) | ValueRef::U128(_) => {
                let decimal = self
                    .vm
                    .object(
                        "java.math.BigDecimal",
                        "Ljava/lang/String;",
                        &[value.to_string()],
                    )
                    .await
                    .map_err(jdbc_error)?;
                ("setBigDecimal(ILjava/math/BigDecimal;)V", decimal)
            }
            ValueRef::Timestamp(_) => {
                return self.bind_timestamp_utc(statement, index, value).await;
            }
            ValueRef::Uuid(_) => return self.bind_other(statement, index, value).await,
        };
        invoke_cached(
            &self.vm,
            &self.method_cache,
            statement,
            method,
            &[JavaValue::Int(index), java_value],
        )
        .await?;
        Ok(())
    }

    async fn bind_timestamp_utc(
        &self,
        statement: &JavaValue,
        index: i32,
        value: &ValueRef<'_>,
    ) -> Result<()> {
        let timestamp = crate::values::boxed_value_ref(&self.vm, value).await?;
        let utc_id = java_string(&self.vm, "UTC").await?;
        let utc_tz = self
            .vm
            .try_invoke(
                "java.util.TimeZone",
                "getTimeZone(Ljava/lang/String;)Ljava/util/TimeZone;",
                &[utc_id],
            )
            .await
            .map_err(vm_error)?;
        let utc_calendar = self
            .vm
            .try_invoke(
                "java.util.Calendar",
                "getInstance(Ljava/util/TimeZone;)Ljava/util/Calendar;",
                &[utc_tz],
            )
            .await
            .map_err(vm_error)?;
        invoke_cached(
            &self.vm,
            &self.method_cache,
            statement,
            "setTimestamp(ILjava/sql/Timestamp;Ljava/util/Calendar;)V",
            &[JavaValue::Int(index), timestamp, utc_calendar],
        )
        .await?;
        Ok(())
    }

    async fn bind_other(
        &self,
        statement: &JavaValue,
        index: i32,
        value: &ValueRef<'_>,
    ) -> Result<()> {
        let java_value = crate::values::boxed_value_ref(&self.vm, value).await?;
        invoke_cached(
            &self.vm,
            &self.method_cache,
            statement,
            "setObject(ILjava/lang/Object;I)V",
            &[
                JavaValue::Int(index),
                java_value,
                JavaValue::Int(JdbcType::Other as i32),
            ],
        )
        .await?;
        Ok(())
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = JdbcQueryResult<'c>;

    fn url(&self) -> &str {
        &self.url
    }

    fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<u64>> + Send
    where
        'c: 'p,
    {
        local_future(async move {
            self.drain_pending_close().await;
            let statement = self.prepare_statement(sql, params).await?;
            let result: Result<u64> = async {
                let try_large = if let Some(supported) = self.supports_large_update {
                    supported
                } else {
                    let resolved = self
                        .method_cache
                        .resolve(&statement, "executeLargeUpdate()J")
                        .is_ok();
                    if !resolved {
                        self.supports_large_update = Some(false);
                    }
                    resolved
                };
                let count = if try_large {
                    match invoke_cached_raw(
                        &self.vm,
                        &self.method_cache,
                        &statement,
                        "executeLargeUpdate()J",
                        &[],
                    )
                    .await
                    {
                        Ok(Ok(value)) => {
                            self.supports_large_update = Some(true);
                            value.as_i64().map_err(jdbc_error)?
                        }
                        Ok(Err(vm_err)) if throwable_is_unsupported_large_update(&vm_err) => {
                            self.supports_large_update = Some(false);
                            i64::from(
                                invoke_cached(
                                    &self.vm,
                                    &self.method_cache,
                                    &statement,
                                    "executeUpdate()I",
                                    &[],
                                )
                                .await?
                                .as_i32()
                                .map_err(jdbc_error)?,
                            )
                        }
                        Ok(Err(vm_err)) => return Err(vm_error(vm_err)),
                        Err(err) => return Err(err),
                    }
                } else {
                    i64::from(
                        invoke_cached(
                            &self.vm,
                            &self.method_cache,
                            &statement,
                            "executeUpdate()I",
                            &[],
                        )
                        .await?
                        .as_i32()
                        .map_err(jdbc_error)?,
                    )
                };
                Ok(u64::try_from(count).unwrap_or(0))
            }
            .await;
            let close_result =
                invoke_cached(&self.vm, &self.method_cache, &statement, "close()V", &[]).await;
            let count = result?;
            close_result?;
            Ok(count)
        })
    }

    fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> impl Future<Output = Result<u64>> + Send
    where
        'c: 'p,
    {
        local_future(async move {
            self.drain_pending_close().await;
            if self.is_closed().await? {
                return Err(jdbc_error("Connection is closed"));
            }
            let statement = invoke_cached(
                &self.vm,
                &self.method_cache,
                &self.inner,
                "createStatement()Ljava/sql/Statement;",
                &[],
            )
            .await?;
            let result: Result<u64> = async {
                let sql_str = java_string(&self.vm, sql).await?;
                let mut is_result_set = invoke_cached(
                    &self.vm,
                    &self.method_cache,
                    &statement,
                    "execute(Ljava/lang/String;)Z",
                    &[sql_str],
                )
                .await?
                .as_bool()
                .map_err(jdbc_error)?;
                let mut total_rows = 0u64;
                loop {
                    if !is_result_set {
                        let update_count = invoke_cached(
                            &self.vm,
                            &self.method_cache,
                            &statement,
                            "getUpdateCount()I",
                            &[],
                        )
                        .await?
                        .as_i32()
                        .map_err(jdbc_error)?;
                        if update_count < 0 {
                            break;
                        }
                        total_rows =
                            total_rows.saturating_add(u64::try_from(update_count).unwrap_or(0));
                    }
                    is_result_set = invoke_cached(
                        &self.vm,
                        &self.method_cache,
                        &statement,
                        "getMoreResults()Z",
                        &[],
                    )
                    .await?
                    .as_bool()
                    .map_err(jdbc_error)?;
                }
                Ok(total_rows)
            }
            .await;
            let close_result =
                invoke_cached(&self.vm, &self.method_cache, &statement, "close()V", &[]).await;
            let rows = result?;
            close_result?;
            Ok(rows)
        })
    }

    fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
    where
        'c: 'p,
    {
        local_future(async move {
            self.drain_pending_close().await;
            let statement = self.prepare_statement(sql, params).await?;
            let result_set = match invoke_cached(
                &self.vm,
                &self.method_cache,
                &statement,
                "executeQuery()Ljava/sql/ResultSet;",
                &[],
            )
            .await
            {
                Ok(result_set) => result_set,
                Err(error) => {
                    drop(
                        invoke_cached(&self.vm, &self.method_cache, &statement, "close()V", &[])
                            .await,
                    );
                    return Err(error);
                }
            };
            JdbcQueryResult::open(
                Arc::clone(&self.vm),
                self.method_cache.clone(),
                result_set,
                statement,
                Some(Arc::clone(&self.pending_close)),
                self.is_sqlite,
            )
            .await
        })
    }

    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        Box::pin(async move {
            let tx = self.begin_transaction().await?;
            Ok(Box::new(DynTransaction::new(tx)) as Box<dyn Transaction + 'c>)
        })
    }

    fn is_dirty(&self) -> bool {
        !matches!(self.state, ConnectionState::Clean)
    }

    fn mark_dirty(&mut self) {
        if self.state == ConnectionState::Clean {
            self.state = ConnectionState::Dirty;
        }
    }

    fn reset(&mut self) -> impl Future<Output = Result<()>> + Send {
        local_future(async move {
            self.drain_pending_close().await;
            if self.is_closed().await? {
                return Err(Error::connection("JDBC connection is closed"));
            }
            let auto_commit = invoke_cached(
                &self.vm,
                &self.method_cache,
                &self.inner,
                "getAutoCommit()Z",
                &[],
            )
            .await?
            .as_bool()
            .map_err(jdbc_error)?;
            if auto_commit {
                let statement = invoke_cached(
                    &self.vm,
                    &self.method_cache,
                    &self.inner,
                    "createStatement()Ljava/sql/Statement;",
                    &[],
                )
                .await?;
                let rollback_sql = java_string(&self.vm, "ROLLBACK").await?;
                let rollback_res = invoke_cached(
                    &self.vm,
                    &self.method_cache,
                    &statement,
                    "execute(Ljava/lang/String;)Z",
                    &[rollback_sql],
                )
                .await;
                drop(
                    invoke_cached(&self.vm, &self.method_cache, &statement, "close()V", &[]).await,
                );
                if let Err(err) = rollback_res
                    && !is_benign_autocommit_rollback_error(&err)
                {
                    self.mark_dirty();
                    return Err(Error::connection(format!(
                        "JDBC connection rollback failed during reset: {err}"
                    )));
                }
            } else {
                invoke_cached(
                    &self.vm,
                    &self.method_cache,
                    &self.inner,
                    "rollback()V",
                    &[],
                )
                .await?;
                invoke_cached(
                    &self.vm,
                    &self.method_cache,
                    &self.inner,
                    "setAutoCommit(Z)V",
                    &[JavaValue::Int(1)],
                )
                .await?;
            }
            if !self.is_valid(5).await? {
                return Err(Error::connection(
                    "JDBC connection failed health check during reset",
                ));
            }
            self.state = ConnectionState::Clean;
            Ok(())
        })
    }

    fn close(&mut self) -> impl Future<Output = Result<()>> + Send {
        local_future(async move {
            self.state = ConnectionState::Closed;
            self.drain_pending_close().await;
            if !self.java_is_closed().await? {
                invoke_cached(&self.vm, &self.method_cache, &self.inner, "close()V", &[]).await?;
            }
            Ok(())
        })
    }

    fn is_healthy(&mut self) -> impl Future<Output = bool> + Send {
        local_future(async move {
            if self.state == ConnectionState::Closed {
                return false;
            }
            self.drain_pending_close().await;
            self.is_valid(5).await.unwrap_or(false)
        })
    }

    fn metadata(&mut self) -> impl Future<Output = Result<Arc<Metadata>>> + Send {
        local_future(async move {
            self.drain_pending_close().await;
            if self.is_closed().await? {
                return Err(jdbc_error("Connection is closed"));
            }
            let metadata = crate::metadata::metadata(self).await?;
            Ok(Arc::new(metadata))
        })
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        dialect_for_jdbc_url(&self.jdbc_url)
    }

    fn match_statement(&self, statement: &Statement) -> StatementMetadata {
        if self.is_h2 && is_h2_query_statement(statement) {
            StatementMetadata::Query
        } else {
            default_match_statement(statement)
        }
    }

    fn is_read_only_sql(&self, sql: &str) -> bool {
        if self.is_h2 {
            is_h2_read_only_sql(sql)
        } else {
            rsql_driver::is_read_only_sql(self.dialect().as_ref(), sql)
        }
    }
}

fn dialect_for_jdbc_url(jdbc_url: &str) -> Box<dyn Dialect> {
    let subprotocol = jdbc_url
        .strip_prefix("jdbc:")
        .and_then(|rest| rest.split_once(':'))
        .map(|(proto, _)| proto.to_ascii_lowercase());
    match subprotocol.as_deref() {
        Some("h2" | "postgresql") => Box::new(PostgreSqlDialect {}),
        Some("mysql" | "mariadb") => Box::new(MySqlDialect {}),
        Some("sqlserver") => Box::new(MsSqlDialect {}),
        Some("sqlite") => Box::new(SQLiteDialect {}),
        Some("duckdb") => Box::new(DuckDbDialect {}),
        Some("redshift") => Box::new(RedshiftSqlDialect {}),
        Some("snowflake") => Box::new(SnowflakeDialect {}),
        Some("clickhouse") => Box::new(ClickHouseDialect {}),
        Some("bigquery") => Box::new(BigQueryDialect {}),
        Some("databricks") => Box::new(DatabricksDialect {}),
        _ => Box::new(GenericDialect {}),
    }
}

pub(crate) async fn java_string(vm: &VM, text: &str) -> Result<JavaValue> {
    vm.try_invoke(
        "java.lang.String",
        "valueOf(Ljava/lang/Object;)Ljava/lang/String;",
        &[text],
    )
    .await
    .map_err(vm_error)
}

fn resolve_declaring_class(object: &JavaValue, method: &str) -> Result<Arc<str>> {
    let paren_idx = method
        .find('(')
        .ok_or_else(|| jdbc_error("Invalid method signature"))?;
    // find returns the byte offset of an ASCII character, always a UTF-8 boundary.
    let (name, descriptor) = method.split_at(paren_idx);
    let object_ref = object.as_object_ref().map_err(jdbc_error)?;
    let concrete = object_ref.class();
    if concrete.method(name, descriptor).is_some() {
        return Ok(Arc::from(concrete.name()));
    }
    let mut visited = HashSet::new();
    visited.insert(concrete.name().to_owned());
    let mut interfaces = VecDeque::new();
    for iface in concrete.interfaces().map_err(jdbc_error)? {
        interfaces.push_back(iface);
    }
    let mut parent = concrete.parent().map_err(jdbc_error)?;
    drop(object_ref);

    while let Some(class) = parent {
        if class.method(name, descriptor).is_some() {
            return Ok(Arc::from(class.name()));
        }
        visited.insert(class.name().to_owned());
        for iface in class.interfaces().map_err(jdbc_error)? {
            interfaces.push_back(iface);
        }
        parent = class.parent().map_err(jdbc_error)?;
    }

    while let Some(iface) = interfaces.pop_front() {
        if !visited.insert(iface.name().to_owned()) {
            continue;
        }
        if iface.method(name, descriptor).is_some() {
            return Ok(Arc::from(iface.name()));
        }
        for super_iface in iface.interfaces().map_err(jdbc_error)? {
            interfaces.push_back(super_iface);
        }
    }

    Err(jdbc_error(format!("Method {method} not found")))
}

pub(crate) async fn invoke_resolved0(
    vm: &VM,
    class: &str,
    method: &str,
    object: &JavaValue,
) -> Result<JavaValue> {
    let parameters = [object.clone()];
    Ok(vm
        .invoke(class, method, &parameters)
        .await
        .map_err(vm_error)?
        .unwrap_or(JavaValue::Object(None)))
}

pub(crate) async fn invoke_resolved1(
    vm: &VM,
    class: &str,
    method: &str,
    object: &JavaValue,
    arg0: JavaValue,
) -> Result<JavaValue> {
    let parameters = [object.clone(), arg0];
    Ok(vm
        .invoke(class, method, &parameters)
        .await
        .map_err(vm_error)?
        .unwrap_or(JavaValue::Object(None)))
}

pub(crate) async fn invoke_resolved(
    vm: &VM,
    class: &str,
    method: &str,
    object: &JavaValue,
    arguments: &[JavaValue],
) -> Result<JavaValue> {
    let mut stack = [
        JavaValue::Object(None),
        JavaValue::Object(None),
        JavaValue::Object(None),
        JavaValue::Object(None),
        JavaValue::Object(None),
        JavaValue::Object(None),
    ];
    let mut heap = Vec::new();
    let parameters: &[JavaValue] = if let Some(dest) = stack.get_mut(..=arguments.len()) {
        let (receiver, rest) = dest.split_at_mut(1);
        receiver.fill(object.clone());
        rest.clone_from_slice(arguments);
        dest
    } else {
        heap.reserve(arguments.len() + 1);
        heap.push(object.clone());
        heap.extend_from_slice(arguments);
        &heap
    };
    Ok(vm
        .invoke(class, method, parameters)
        .await
        .map_err(vm_error)?
        .unwrap_or(JavaValue::Object(None)))
}

/// Resolve and invoke instance methods using the connection's [`MethodCache`].
pub(crate) async fn invoke_cached(
    vm: &VM,
    cache: &MethodCache,
    object: &JavaValue,
    method: &'static str,
    arguments: &[JavaValue],
) -> Result<JavaValue> {
    let class = cache.resolve(object, method)?;
    invoke_resolved(vm, &class, method, object, arguments).await
}

/// Resolve and invoke an instance method, returning raw [`ristretto_vm::Error`] exceptions
/// so callers can inspect the thrown Java exception class directly before stringification.
async fn invoke_cached_raw(
    vm: &VM,
    cache: &MethodCache,
    object: &JavaValue,
    method: &'static str,
    arguments: &[JavaValue],
) -> Result<std::result::Result<JavaValue, ristretto_vm::Error>> {
    let class = cache.resolve(object, method)?;
    let mut stack = [
        JavaValue::Object(None),
        JavaValue::Object(None),
        JavaValue::Object(None),
        JavaValue::Object(None),
        JavaValue::Object(None),
        JavaValue::Object(None),
    ];
    let mut heap = Vec::new();
    let parameters: &[JavaValue] = if let Some(dest) = stack.get_mut(..=arguments.len()) {
        if let Some((first, rest)) = dest.split_first_mut() {
            *first = object.clone();
            rest.clone_from_slice(arguments);
        }
        dest
    } else {
        heap.reserve(arguments.len() + 1);
        heap.push(object.clone());
        heap.extend_from_slice(arguments);
        &heap
    };
    Ok(vm
        .invoke(&class, method, parameters)
        .await
        .map(|opt| opt.unwrap_or(JavaValue::Object(None))))
}

// Ristretto uses non-Send futures on WASM. Keep rsql's Send interface while enforcing
// that these futures are polled and dropped on the thread that created them.
#[cfg(target_family = "wasm")]
pub(crate) fn local_future<F: Future>(future: F) -> send_wrapper::SendWrapper<F> {
    send_wrapper::SendWrapper::new(future)
}

#[cfg(not(target_family = "wasm"))]
pub(crate) const fn local_future<F: Future>(future: F) -> F {
    future
}

const fn is_h2_query_statement(statement: &Statement) -> bool {
    matches!(
        statement,
        Statement::ShowTables { .. }
            | Statement::ShowSchemas { .. }
            | Statement::ShowColumns { .. }
            | Statement::ShowVariable { .. }
            | Statement::Call(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::QueryResult;
    use sqlparser::dialect::GenericDialect;
    use sqlparser::parser::Parser;

    #[test]
    fn query_result_is_send_unpin_debug() {
        fn assert_traits<T: QueryResult + Unpin + Send + fmt::Debug>() {}
        assert_traits::<JdbcQueryResult<'_>>();
    }

    #[test]
    fn h2_query_statement_classification() {
        for (sql, expected) in [
            ("SHOW TABLES", true),
            ("SHOW SCHEMAS", true),
            ("SHOW COLUMNS FROM person", true),
            ("SHOW TIME ZONE", true),
            ("CALL H2VERSION()", true),
            ("SELECT 1", false),
            ("INSERT INTO person VALUES (1)", false),
        ] {
            let statements = Parser::parse_sql(&GenericDialect {}, sql).expect("valid SQL");
            assert_eq!(is_h2_query_statement(&statements[0]), expected, "{sql}");
        }
    }

    #[test]
    fn vm_error_formats_non_throwable() {
        let error = vm_error(ristretto_vm::Error::InternalError("boom".into()));
        assert!(error.to_string().contains("JDBC:"));
        assert!(error.to_string().contains("boom"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_non_utf8_classpath() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::path::PathBuf;

        let options = Options {
            url: "jdbc:test:db".into(),
            driver: None,
            classpath: vec![PathBuf::from(OsString::from_vec(vec![0xff]))],
            dependencies: Vec::new(),
            enable_native_access: false,
            allow_unsafe_h2: false,
        };
        let error = Connection::new("jdbc:test:db", options)
            .await
            .expect_err("non-UTF-8 classpath should fail");
        assert!(error.to_string().contains("UTF-8"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn empty_classpath_and_method_cache_resolution() -> Result<()> {
        let options = Options {
            url: "jdbc:missing:db".into(),
            driver: None,
            classpath: Vec::new(),
            dependencies: Vec::new(),
            enable_native_access: false,
            allow_unsafe_h2: false,
        };
        assert!(Connection::new("jdbc:missing:db", options).await.is_err());

        let vm = VM::new(ConfigurationBuilder::new().build().map_err(jdbc_error)?)
            .await
            .map_err(vm_error)?;
        let object = vm
            .object("java.lang.Object", "", &[] as &[JavaValue])
            .await
            .map_err(vm_error)?;
        let cache = MethodCache::default();

        let invalid_sig = invoke_cached(&vm, &cache, &object, "no_parens", &[])
            .await
            .expect_err("invalid signature should fail");
        assert!(invalid_sig.to_string().contains("Invalid method signature"));

        let missing_method = invoke_cached(&vm, &cache, &object, "nonExistentMethod()V", &[])
            .await
            .expect_err("missing method should fail");
        assert!(missing_method.to_string().contains("not found"));

        // Inherited method lookup on String (resolved on java/lang/Object or java/lang/String)
        // populates the cache and serves subsequent calls from cache.
        let text = java_string(&vm, "hello").await?;
        assert!(cache.resolve(&text, "nonExistentMethod()V").is_err());
        // A call wider than the inline argument buffer must still reach VM method resolution.
        let wide = vec![JavaValue::Int(1); 6];
        assert!(
            invoke_resolved(&vm, "java/lang/String", "missing(IIIIII)V", &text, &wide)
                .await
                .is_err()
        );
        let first_class = cache.resolve(&text, "hashCode()I")?;
        let second_class = cache.resolve(&text, "hashCode()I")?;
        assert!(Arc::ptr_eq(&first_class, &second_class));

        let length = invoke_cached(&vm, &cache, &text, "length()I", &[])
            .await?
            .as_i32()
            .map_err(jdbc_error)?;
        assert_eq!(length, 5);

        Ok(())
    }

    #[test]
    fn h2_read_only_blocks_line_comment_differential_and_write_functions() {
        assert!(!is_h2_read_only_sql(
            "SELECT 1 -// '\n1; DROP TABLE users -- '"
        ));
        assert!(!is_h2_read_only_sql("SELECT 1 // comment\n"));
        assert!(!is_h2_read_only_sql("SELECT 1; DROP TABLE users"));
        assert!(!is_h2_read_only_sql("SELECT FILE_WRITE('x', '/tmp/a')"));
        assert!(!is_h2_read_only_sql(
            "SELECT CSVWRITE('/tmp/a.csv', 'SELECT 1')"
        ));
        assert!(!is_h2_read_only_sql(
            "SELECT LINK_SCHEMA('PUBLIC', '', '', '', '', '')"
        ));
        assert!(is_h2_read_only_sql("SELECT 'http://example.com'"));
        assert!(is_h2_read_only_sql("SELECT 1;"));
    }

    #[test]
    fn h2_read_only_blocks_dollar_quotes_escape_strings_and_unicode_literals() {
        // Tagged and untagged dollar-quoted strings create lexer differentials between
        // PostgreSqlDialect (string literal) and H2 (identifier for `$a$`).
        assert!(!is_h2_read_only_sql(
            r#"SELECT $a$ || CSVWRITE('/tmp/pwn.csv', 'SELECT 1') || $a$ FROM (SELECT '' AS "$A$")"#
        ));
        assert!(!is_h2_read_only_sql(
            "SELECT $$ || CSVWRITE('/tmp/pwn.csv', 'SELECT 1') || $$"
        ));
        assert!(!is_h2_read_only_sql("SELECT $tag_1$hello$tag_1$"));
        assert!(!is_h2_read_only_sql("SELECT $1$hello$1$"));
        assert!(!is_h2_read_only_sql("SELECT $α$hello$α$"));

        // PostgreSQL `E'...'` / `e'...'` escape strings create quote-boundary differentials with H2.
        assert!(!is_h2_read_only_sql(
            r"SELECT E'\' || CSVWRITE('/tmp/pwn.csv', 'SELECT 1') || ' || E'\''"
        ));
        assert!(!is_h2_read_only_sql(
            r"SELECT e'\' || CSVWRITE('/tmp/pwn.csv', 'SELECT 1') || ' || e'\''"
        ));
        assert!(!is_h2_read_only_sql(
            r"SELECT 1e'\' || CSVWRITE('/tmp/pwn.csv', 'SELECT 1') || ' || e'\''"
        ));

        // Unicode string literals (`U&'...'`), Unicode delimited identifiers (`U&"..."`), and
        // backtick-quoted identifiers create additional differentials with PostgreSqlDialect.
        assert!(!is_h2_read_only_sql(
            r#"SELECT U&"\0043SVWRITE"('/tmp/pwn.csv', 'SELECT 1')"#
        ));
        assert!(!is_h2_read_only_sql("SELECT U&'hello'"));
        assert!(!is_h2_read_only_sql("SELECT u&'hello'"));
        assert!(!is_h2_read_only_sql(
            "SELECT 1 -` '` || CSVWRITE(CHAR(97), CHAR(98)) || `' -` 1"
        ));

        // MSSQLServer compatibility mode bracket-quoted identifiers (`[...]`) create quote-boundary
        // differentials with PostgreSqlDialect array subscripting.
        assert!(!is_h2_read_only_sql(
            "SELECT (1)[']; DROP TABLE users; -- ']"
        ));
        assert!(!is_h2_read_only_sql("SELECT [a']; DROP TABLE users; -- ']"));
        assert!(!is_h2_read_only_sql("SELECT [id] FROM users"));

        // Normal H2 read-only SELECT queries remain allowed.
        assert!(is_h2_read_only_sql(
            "SELECT id, name FROM users WHERE id = 1 ORDER BY id LIMIT 10"
        ));
        assert!(is_h2_read_only_sql(
            r#"SELECT 'E''quoted''', '$a$', "$A$", 'U&"test"', 'a`b', '[hello]'"#
        ));
        assert!(is_h2_read_only_sql("SELECT 1e5 + 2.5e-3, X'deadbeef', $1"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn closed_connection_reports_dirty_unhealthy_and_fails_reset() -> Result<()> {
        let vm = VM::new(ConfigurationBuilder::new().build().map_err(jdbc_error)?)
            .await
            .map_err(vm_error)?;
        let object = vm
            .object("java.lang.Object", "", &[] as &[JavaValue])
            .await
            .map_err(vm_error)?;
        let mut conn = Connection {
            url: "jdbc:h2:mem:test".to_string(),
            jdbc_url: "jdbc:h2:mem:test".to_string(),
            is_h2: true,
            is_sqlite: false,
            supports_large_update: None,
            state: ConnectionState::Clean,
            vm,
            inner: object,
            method_cache: MethodCache::default(),
            pending_close: Arc::new(Mutex::new(Vec::new())),
        };
        assert!(!conn.is_dirty());

        conn.mark_dirty();
        assert!(conn.is_dirty());

        conn.state = ConnectionState::Closed;
        assert!(conn.is_dirty());
        // mark_dirty must never downgrade Closed back to Dirty.
        conn.mark_dirty();
        assert_eq!(conn.state, ConnectionState::Closed);
        assert!(conn.is_closed().await?);
        assert!(!conn.is_healthy().await);
        assert!(conn.reset().await.is_err());
        Ok(())
    }

    #[test]
    fn redact_jdbc_error_strips_embedded_credentials() {
        let raw = "jdbc:postgresql://alice:TopSecretPw@localhost:5432/app";
        let err = Error::io(format!("No suitable driver found for {raw}"));
        let sanitized = redact_jdbc_error(&err, raw, raw);
        assert!(!sanitized.to_string().contains("TopSecretPw"));
        assert!(
            sanitized
                .to_string()
                .contains("alice:***@localhost:5432/app")
        );
    }
}
