use crate::metadata;
use crate::results::PolarsQueryResult;
use polars::frame::DataFrame;
use polars_sql::SQLContext;
use rsql_driver::{BoxFuture, BoxQueryResult, Error, Metadata, Result, TypedConnection, ValueRef};
use std::borrow::Cow;
use std::fmt::{Debug, Formatter, Write};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

/// Connection for drivers based on Polars `SQLContext`.
pub struct Connection {
    url: String,
    context: Arc<Mutex<SQLContext>>,
}

impl Connection {
    /// Create a new `Connection`.
    ///
    /// # Errors
    /// if the URL is invalid.
    pub fn new(
        url: &str,
        context: SQLContext,
    ) -> impl Future<Output = Result<Self>> + Send + use<> {
        std::future::ready(Ok(Self {
            url: url.to_string(),
            context: Arc::new(Mutex::new(context)),
        }))
    }

    /// Get the `SQLContext`.
    pub(crate) fn context(&self) -> Arc<Mutex<SQLContext>> {
        Arc::clone(&self.context)
    }

    async fn collect_query(&self, sql: Cow<'_, str>) -> Result<DataFrame> {
        #[cfg(not(target_family = "wasm"))]
        {
            let context = Arc::clone(&self.context);
            let sql_owned = sql.into_owned();
            tokio::task::spawn_blocking(move || {
                let lazy_frame = {
                    let mut guard = context.blocking_lock();
                    guard
                        .execute(&sql_owned)
                        .map_err(|error| Error::io(error.to_string()))?
                };
                lazy_frame
                    .collect()
                    .map_err(|error| Error::io(error.to_string()))
            })
            .await
            .map_err(|error| Error::io(error.to_string()))?
        }

        #[cfg(target_family = "wasm")]
        {
            let lazy_frame = {
                let mut guard = self.context.lock().await;
                guard
                    .execute(sql.as_ref())
                    .map_err(|error| Error::io(error.to_string()))?
            };
            lazy_frame
                .collect()
                .map_err(|error| Error::io(error.to_string()))
        }
    }
}

/// Get the table name from the file name.
///
/// # Errors
/// if the file name is invalid.
pub fn get_table_name<S: AsRef<str>>(file_name: S) -> Result<String> {
    let file_name = file_name.as_ref();
    let file_name = Path::new(file_name)
        .file_name()
        .ok_or_else(|| Error::invalid_url("Invalid file name"))?
        .to_str()
        .ok_or_else(|| Error::invalid_url("Invalid file name"))?;
    let table_name = file_name.split('.').next().unwrap_or(file_name);
    Ok(table_name.to_string())
}

impl TypedConnection for Connection {
    type QueryResult<'c> = PolarsQueryResult;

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
        let sql = substitute_params(sql, params);
        let data_frame = self.collect_query(sql).await?;
        let rows =
            u64::try_from(data_frame.height()).map_err(|error| Error::io(error.to_string()))?;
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
        let sql = substitute_params(sql, params);
        let data_frame = self.collect_query(sql).await?;
        Ok(PolarsQueryResult::from_data_frame(data_frame))
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        metadata::get_metadata(self).await
    }
}

impl rsql_driver::Connection for Connection {
    fn url(&self) -> &str {
        <Self as TypedConnection>::url(self)
    }

    fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        Box::pin(<Self as TypedConnection>::execute_refs(self, sql, params))
    }

    fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p,
    {
        Box::pin(async move {
            let res = <Self as TypedConnection>::query_refs(self, sql, params).await?;
            let boxed: BoxQueryResult<'c> = Box::pin(res);
            Ok(boxed)
        })
    }

    fn metadata(&mut self) -> BoxFuture<'_, Result<Arc<Metadata>>> {
        Box::pin(<Self as TypedConnection>::metadata(self))
    }
}

/// Substitute `?` placeholders with inline values for engines without native bind support.
fn substitute_params<'a>(sql: &'a str, params: &[ValueRef<'_>]) -> Cow<'a, str> {
    if params.is_empty() || !sql.contains('?') {
        return Cow::Borrowed(sql);
    }

    let mut result = String::with_capacity(sql.len() + params.len() * 8);
    let mut param_index = 0;
    let mut chars = sql.chars();
    let mut replaced = false;

    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                result.push(ch);
                for ch in chars.by_ref() {
                    result.push(ch);
                    if ch == '\'' {
                        break;
                    }
                }
            }
            '"' => {
                result.push(ch);
                for ch in chars.by_ref() {
                    result.push(ch);
                    if ch == '"' {
                        break;
                    }
                }
            }
            '?' => {
                if let Some(value) = params.get(param_index) {
                    write_value_inline(value, &mut result);
                    param_index += 1;
                    replaced = true;
                } else {
                    result.push(ch);
                }
            }
            _ => result.push(ch),
        }
    }

    if replaced {
        Cow::Owned(result)
    } else {
        Cow::Borrowed(sql)
    }
}

fn write_value_inline(value: &ValueRef<'_>, out: &mut String) {
    match value {
        ValueRef::Null => out.push_str("NULL"),
        ValueRef::Bool(v) => out.push_str(if *v { "TRUE" } else { "FALSE" }),
        ValueRef::Str(v) | ValueRef::Json(v) => {
            out.push('\'');
            for ch in v.chars() {
                if ch == '\'' {
                    out.push('\'');
                }
                out.push(ch);
            }
            out.push('\'');
        }
        ValueRef::Bytes(v) => {
            out.push_str("X'");
            for byte in *v {
                write!(out, "{byte:02x}").unwrap_or_default();
            }
            out.push('\'');
        }
        other => {
            other.write_display(out).unwrap_or_default();
        }
    }
}

#[expect(
    clippy::missing_fields_in_debug,
    reason = "SQLContext does not implement Debug"
)]
impl Debug for Connection {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("url", &self.url)
            .finish()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use polars::prelude::{Column, DataFrame, IntoLazy, NamedFrom, Series};
    use rsql_driver::{
        QueryResult, QueryResultExt, Row, RowExt, TypedConnectionExt, Value, collect_params,
    };

    fn sample_users_df(ids: &[i64], names: &[&str]) -> DataFrame {
        let id_series = Series::new("id".into(), ids);
        let name_series = Series::new("name".into(), names);
        DataFrame::new_infer_height(vec![Column::from(id_series), Column::from(name_series)])
            .expect("valid sample DataFrame")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_connection() -> Result<()> {
        let data_frame = sample_users_df(&[1, 2], &["John Doe", "Jane Smith"]);
        let context = SQLContext::new();
        context.register("users", data_frame.lazy());
        let mut connection = Connection::new("polars://", context).await?;

        let mut query_result = connection
            .query("SELECT id, name FROM users ORDER BY id", ())
            .await?;

        let col_names: Vec<&str> = query_result.schema().column_names().collect();
        assert_eq!(col_names, vec!["id", "name"]);

        let row1 = query_result
            .next()
            .await?
            .expect("first row")
            .to_owned_values()?;
        assert_eq!(
            row1,
            vec![Value::I64(1), Value::String("John Doe".to_string())]
        );

        let row2 = query_result
            .next()
            .await?
            .expect("second row")
            .to_owned_values()?;
        assert_eq!(
            row2,
            vec![Value::I64(2), Value::String("Jane Smith".to_string())]
        );
        assert!(query_result.next().await?.is_none());

        TypedConnection::close(&mut connection).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_query_with_params() -> Result<()> {
        let data_frame = sample_users_df(&[1, 2, 3], &["Alice", "Bob", "Charlie"]);
        let context = SQLContext::new();
        context.register("users", data_frame.lazy());
        let mut connection = Connection::new("polars://", context).await?;

        let id_param: i64 = 2;
        let mut query_result = connection
            .query("SELECT id, name FROM users WHERE id = ?", (id_param,))
            .await?;

        let col_names: Vec<&str> = query_result.schema().column_names().collect();
        assert_eq!(col_names, vec!["id", "name"]);
        let row = query_result.next().await?.expect("row");
        assert_eq!(row.get::<i64>(0)?, 2);
        assert_eq!(row.get::<&str>(1)?, "Bob");
        assert!(query_result.next().await?.is_none());

        TypedConnection::close(&mut connection).await?;
        Ok(())
    }

    #[test]
    fn test_substitute_params_empty() {
        let sql = "SELECT * FROM users";
        let result = substitute_params(sql, &[]);
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(result, "SELECT * FROM users");
    }

    #[test]
    fn test_substitute_params_with_values() {
        let id: i32 = 42;
        let name = "Alice";
        let raw: [&dyn rsql_driver::ToSql; 2] = [&id, &name];
        let params = collect_params(&raw);
        let result = substitute_params("SELECT * FROM users WHERE id = ? AND name = ?", &params);
        assert_eq!(
            result,
            "SELECT * FROM users WHERE id = 42 AND name = 'Alice'"
        );
    }

    #[test]
    fn test_substitute_params_preserves_string_literal() {
        let id: i32 = 1;
        let raw: [&dyn rsql_driver::ToSql; 1] = [&id];
        let params = collect_params(&raw);
        let result = substitute_params("SELECT * FROM t WHERE x = '?' AND id = ?", &params);
        assert_eq!(result, "SELECT * FROM t WHERE x = '?' AND id = 1");
    }

    #[test]
    fn test_substitute_params_null() {
        let val: Option<String> = None;
        let raw: [&dyn rsql_driver::ToSql; 1] = [&val];
        let params = collect_params(&raw);
        let result = substitute_params("SELECT * FROM t WHERE x = ?", &params);
        assert_eq!(result, "SELECT * FROM t WHERE x = NULL");
    }

    #[test]
    fn test_substitute_params_bytes() {
        let bytes = vec![0x00u8, 0xab, 0xff];
        let raw: [&dyn rsql_driver::ToSql; 1] = [&bytes];
        let params = collect_params(&raw);
        let result = substitute_params("SELECT ?", &params);
        assert_eq!(result, "SELECT X'00abff'");
    }

    #[test]
    fn test_substitute_params_edge_cases_and_get_table_name() {
        // Double-quoted identifier containing '?', bools, escaped single quote in str, extra '?'
        let b_true = true;
        let b_false = false;
        let quoted = "O'Brien";
        let raw: [&dyn rsql_driver::ToSql; 3] = [&b_true, &b_false, &quoted];
        let params = collect_params(&raw);
        let result = substitute_params(
            r#"SELECT "col?" FROM t WHERE a = ? AND b = ? AND name = ? AND extra = ?"#,
            &params,
        );
        assert_eq!(
            result,
            r#"SELECT "col?" FROM t WHERE a = TRUE AND b = FALSE AND name = 'O''Brien' AND extra = ?"#
        );

        // Placeholder only inside quotes with params supplied -> Cow::Borrowed
        let one: i32 = 1;
        let raw_one: [&dyn rsql_driver::ToSql; 1] = [&one];
        let params_one = collect_params(&raw_one);
        let borrowed = substitute_params("SELECT '?' FROM t", &params_one);
        assert!(matches!(borrowed, Cow::Borrowed(_)));

        // ValueRef::Json must be properly SQL-quoted and single-quote escaped
        let json_sub = substitute_params(
            "SELECT * FROM t WHERE payload = ?",
            &[ValueRef::Json(r#"{"name":"O'Brien"}"#)],
        );
        assert_eq!(
            json_sub,
            r#"SELECT * FROM t WHERE payload = '{"name":"O''Brien"}'"#
        );

        // get_table_name
        assert_eq!(
            get_table_name("/tmp/data/users.csv").expect("name"),
            "users"
        );
        assert_eq!(
            get_table_name("archive.tar.gz").expect("multi dot"),
            "archive"
        );
        assert!(get_table_name("").is_err());
        assert!(get_table_name("/").is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_connection_dyn_execute_prepare_health_errors_and_debug() -> Result<()> {
        let data_frame = sample_users_df(&[1, 2, 3], &["Alice", "Bob", "Cara"]);
        let context = SQLContext::new();
        context.register("users", data_frame.lazy());
        let mut connection = Connection::new("polars://test", context).await?;

        assert!(format!("{connection:?}").contains("polars://test"));
        assert_eq!(TypedConnection::url(&connection), "polars://test");
        assert!(TypedConnection::is_healthy(&mut connection).await);

        let stmt = TypedConnection::prepare(&mut connection, "SELECT id FROM users").await?;
        assert_eq!(stmt.effective_sql(), "SELECT id FROM users");

        let affected =
            TypedConnection::execute_refs(&mut connection, "SELECT * FROM users", &[]).await?;
        assert_eq!(affected, 3);

        let qr = connection.query("SELECT id FROM users", ()).await?;
        assert!(format!("{qr:?}").contains("PolarsQueryResult"));
        drop(qr);

        // Invalid SQL errors and runtime collect error
        assert!(
            TypedConnection::query_refs(&mut connection, "SELECT * FROM nonexistent_table", &[])
                .await
                .is_err()
        );
        assert!(
            TypedConnection::query_refs(
                &mut connection,
                "SELECT CAST(name AS INT) FROM users",
                &[]
            )
            .await
            .is_err()
        );
        assert!(
            TypedConnection::execute_refs(&mut connection, "INVALID SQL SYNTAX", &[])
                .await
                .is_err()
        );

        // Exercise dyn rsql_driver::Connection impl
        let dyn_conn: &mut dyn rsql_driver::Connection = &mut connection;
        assert_eq!(dyn_conn.url(), "polars://test");
        let count = dyn_conn
            .execute_refs("SELECT id FROM users WHERE id > ?", &[ValueRef::I64(1)])
            .await?;
        assert_eq!(count, 2);

        let mut dyn_res = dyn_conn
            .query_refs("SELECT name FROM users WHERE id = ?", &[ValueRef::I64(3)])
            .await?;
        let row = dyn_res.next().await?.expect("row");
        assert_eq!(row.get::<&str>(0)?, "Cara");
        drop(dyn_res);

        let meta = dyn_conn.metadata().await?;
        assert_eq!(meta.catalogs().len(), 1);

        dyn_conn.close().await?;
        Ok(())
    }
}
