use crate::Options;
use crate::jdbc_type::JdbcType;
use crate::results::JdbcQueryResult;
use ristretto_vm::{ClassPath, ConfigurationBuilder, Reference, VM, Value as JavaValue};
use rsql_driver::{
    Error, Metadata, Result, StatementMetadata, TypedConnection, ValueRef, default_match_statement,
};
use sqlparser::ast::Statement;
use std::collections::HashMap;
use std::fmt::Display;
use std::future::Future;
use std::sync::{Arc, Mutex};

pub(crate) fn jdbc_error(error: impl Display) -> Error {
    Error::io(format!("JDBC: {error}"))
}

pub(crate) fn vm_error(error: ristretto_vm::Error) -> Error {
    if let ristretto_vm::Error::Throwable(value) = &error
        && let Ok(object) = value.as_object_ref()
        && let Ok(message) = object.value("detailMessage")
        && let Ok(message) = message.as_string()
    {
        return jdbc_error(format!("{}: {message}", object.class().name()));
    }
    jdbc_error(error)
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

/// A JDBC connection and its embedded JVM.
#[derive(Debug)]
pub struct Connection {
    url: String,
    is_h2: bool,
    pub(crate) vm: Arc<VM>,
    pub(crate) inner: JavaValue,
    pub(crate) method_cache: MethodCache,
    pub(crate) pending_close: Arc<Mutex<Vec<JavaValue>>>,
}

impl Connection {
    /// Connect using explicit options (also used by database-specific wrappers).
    ///
    /// # Errors
    /// Returns an error if JVM initialization, driver loading, or connection fails.
    pub async fn new(url: &str, options: Options) -> Result<Self> {
        local_future(Self::connect(url, options)).await
    }

    /// Returns whether the underlying JDBC connection is closed.
    ///
    /// # Errors
    /// Returns an error if the JVM cannot determine the connection state.
    pub async fn is_closed(&self) -> Result<bool> {
        local_future(async {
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
        })
        .await
    }

    async fn connect(url: &str, options: Options) -> Result<Self> {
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
        let mut configuration =
            ConfigurationBuilder::new().add_runtime_argument("--enable-native-access=ALL-UNNAMED");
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
                .map_err(vm_error)?;
            invoke_cached(
                &vm,
                &method_cache,
                &driver,
                "connect(Ljava/lang/String;Ljava/util/Properties;)Ljava/sql/Connection;",
                &[jdbc_url, properties],
            )
            .await?
        } else {
            vm.try_invoke(
                "java.sql.DriverManager",
                "getConnection(Ljava/lang/String;Ljava/util/Properties;)Ljava/sql/Connection;",
                &[jdbc_url, properties],
            )
            .await
            .map_err(vm_error)?
        };
        if connection.is_null() {
            return Err(jdbc_error("Driver does not accept the JDBC URL"));
        }
        Ok(Self {
            url: url.into(),
            is_h2: options.url.starts_with("jdbc:h2:"),
            vm,
            inner: connection,
            method_cache,
            pending_close: Arc::new(Mutex::new(Vec::new())),
        })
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
        if matches!(value, ValueRef::Uuid(_))
            || (!self.is_h2 && matches!(value, ValueRef::Map(_) | ValueRef::Json(_)))
        {
            let object = crate::values::boxed_value_ref(&self.vm, value).await?;
            invoke_cached(
                &self.vm,
                &self.method_cache,
                statement,
                "setObject(ILjava/lang/Object;I)V",
                &[
                    JavaValue::Int(index),
                    object,
                    JavaValue::Int(JdbcType::Other as i32),
                ],
            )
            .await?;
            return Ok(());
        }
        let (method, java_value) = self.setter_and_value(value).await?;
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

    async fn setter_and_value(&self, value: &ValueRef<'_>) -> Result<(&'static str, JavaValue)> {
        let pair = match value {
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
            ValueRef::Array(_) => (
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
            ValueRef::Date(_)
            | ValueRef::Time(_)
            | ValueRef::DateTime(_)
            | ValueRef::Timestamp(_) => {
                let setter = match value {
                    ValueRef::Date(_) => "setDate(ILjava/sql/Date;)V",
                    ValueRef::Time(_) => "setObject(ILjava/lang/Object;)V",
                    _ => "setTimestamp(ILjava/sql/Timestamp;)V",
                };
                (
                    setter,
                    crate::values::boxed_value_ref(&self.vm, value).await?,
                )
            }
            ValueRef::Uuid(_) => (
                "setString(ILjava/lang/String;)V",
                java_string(&self.vm, &value.to_string()).await?,
            ),
        };
        Ok(pair)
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
                let count = invoke_cached(
                    &self.vm,
                    &self.method_cache,
                    &statement,
                    "executeUpdate()I",
                    &[],
                )
                .await?
                .as_i32()
                .map_err(jdbc_error)?;
                Ok(u64::try_from(count)?)
            }
            .await;
            let close_result =
                invoke_cached(&self.vm, &self.method_cache, &statement, "close()V", &[]).await;
            let count = result?;
            close_result?;
            Ok(count)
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
            match JdbcQueryResult::open(
                Arc::clone(&self.vm),
                self.method_cache.clone(),
                result_set,
                statement.clone(),
                Some(Arc::clone(&self.pending_close)),
            )
            .await
            {
                Ok(result) => Ok(result),
                Err(error) => {
                    drop(
                        invoke_cached(&self.vm, &self.method_cache, &statement, "close()V", &[])
                            .await,
                    );
                    Err(error)
                }
            }
        })
    }

    fn close(&mut self) -> impl Future<Output = Result<()>> + Send {
        local_future(async move {
            self.drain_pending_close().await;
            if !self.is_closed().await? {
                invoke_cached(&self.vm, &self.method_cache, &self.inner, "close()V", &[]).await?;
            }
            Ok(())
        })
    }

    fn is_healthy(&mut self) -> impl Future<Output = bool> + Send {
        local_future(async move {
            self.drain_pending_close().await;
            !self.is_closed().await.unwrap_or(true)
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

    fn match_statement(&self, statement: &Statement) -> StatementMetadata {
        if self.is_h2 && is_h2_query_statement(statement) {
            StatementMetadata::Query
        } else {
            default_match_statement(statement)
        }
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
    let (name, descriptor) = method
        .split_at_checked(paren_idx)
        .ok_or_else(|| jdbc_error("Invalid method signature"))?;
    let object_ref = object.as_object_ref().map_err(jdbc_error)?;
    let concrete = object_ref.class();
    if concrete.method(name, descriptor).is_some() {
        return Ok(Arc::from(concrete.name()));
    }
    let mut class = concrete
        .parent()
        .map_err(jdbc_error)?
        .ok_or_else(|| jdbc_error(format!("Method {method} not found")))?;
    drop(object_ref);
    while class.method(name, descriptor).is_none() {
        class = class
            .parent()
            .map_err(jdbc_error)?
            .ok_or_else(|| jdbc_error(format!("Method {method} not found")))?;
    }
    Ok(Arc::from(class.name()))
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
        fn assert_traits<T: QueryResult + Unpin + Send + std::fmt::Debug>() {}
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
}
