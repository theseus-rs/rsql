use crate::error::{Error, Result};
use crate::{Metadata, ToSql, Value};
use async_trait::async_trait;
use sqlparser::ast::{Query, SetExpr, Statement, TableFactor};
use sqlparser::dialect::{Dialect, GenericDialect};
use sqlparser::parser::Parser;

use i18n_inflector::language_profile;
use jiff::civil::DateTime;
use jiff::tz::Offset;
use jiff::{Timestamp, ToSpan};
use std::fmt::Debug;

/// A single row of a query result.
pub type Row = Vec<Value>;

/// Convert `?` placeholders to numbered `$1, $2, ...` placeholders.
/// Used by PostgreSQL-family drivers.
#[must_use]
pub fn convert_to_numbered_placeholders(sql: &str) -> String {
    convert_question_marks(sql, "$")
}

/// Convert `?` placeholders to numbered `@P1, @P2, ...` placeholders.
/// Used by SQL Server (tiberius) drivers.
#[must_use]
pub fn convert_to_at_placeholders(sql: &str) -> String {
    convert_question_marks(sql, "@P")
}

fn convert_question_marks(sql: &str, prefix: &str) -> String {
    let mut result = String::with_capacity(sql.len());
    let mut param_index = 0u32;
    let mut chars = sql.chars();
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
                param_index += 1;
                result.push_str(prefix);
                result.push_str(&param_index.to_string());
            }
            _ => result.push(ch),
        }
    }
    result
}

/// Results from a query.
#[async_trait]
pub trait QueryResult: Debug + Send + Sync {
    /// Returns the column names of the query result.
    fn columns(&self) -> &[String];

    /// Returns the next row in the query result, or `None` if there are no more rows.
    async fn next(&mut self) -> Option<&Row>;

    /// Returns `true` if additional rows existed beyond the configured row limit.
    fn truncated(&self) -> bool {
        false
    }
}

/// Query result with a limit.
#[derive(Debug)]
pub struct LimitQueryResult {
    inner: Box<dyn QueryResult>,
    row_index: usize,
    limit: usize,
    checked_truncation: bool,
    truncated: bool,
}

impl LimitQueryResult {
    /// Creates a new [`LimitQueryResult`] wrapping `inner` and returning at most `limit` rows.
    #[must_use]
    pub fn new(inner: Box<dyn QueryResult>, limit: usize) -> Self {
        Self {
            inner,
            row_index: 0,
            limit,
            checked_truncation: false,
            truncated: false,
        }
    }
}

#[async_trait]
impl QueryResult for LimitQueryResult {
    fn columns(&self) -> &[String] {
        self.inner.columns()
    }

    async fn next(&mut self) -> Option<&Row> {
        if self.row_index >= self.limit {
            if !self.checked_truncation {
                self.checked_truncation = true;
                if self.inner.next().await.is_some() {
                    self.truncated = true;
                }
            }
            return None;
        }

        let value = self.inner.next().await;
        if value.is_some() {
            self.row_index += 1;
        }
        value
    }

    fn truncated(&self) -> bool {
        self.truncated || self.inner.truncated()
    }
}

/// In-memory query result.
#[derive(Clone, Debug, Default)]
pub struct MemoryQueryResult {
    columns: Vec<String>,
    row_index: usize,
    rows: Vec<Row>,
}

impl MemoryQueryResult {
    /// Creates a new [`MemoryQueryResult`] with the given column names and rows.
    #[must_use]
    pub const fn new(columns: Vec<String>, rows: Vec<Row>) -> Self {
        Self {
            columns,
            row_index: 0,
            rows,
        }
    }
}

#[async_trait]
impl QueryResult for MemoryQueryResult {
    fn columns(&self) -> &[String] {
        &self.columns
    }

    async fn next(&mut self) -> Option<&Row> {
        if self.row_index >= self.rows.len() {
            return None;
        }
        let row = &self.rows[self.row_index];
        self.row_index += 1;
        Some(row)
    }
}

/// Returns `true` if `sql` parses cleanly under `dialect` and every statement is read-only.
///
/// Rejects DML, DDL, data-modifying CTEs, `SELECT ... INTO`, locking clauses, `COPY`, `ATTACH`,
/// `PRAGMA` assignments, multi-statement writes, and unparseable SQL.
#[must_use]
pub fn is_read_only_sql(dialect: &dyn Dialect, sql: &str) -> bool {
    let Ok(statements) = Parser::parse_sql(dialect, sql) else {
        return false;
    };
    if statements.is_empty() {
        return false;
    }
    statements.iter().all(is_read_only_statement)
}

fn is_read_only_statement(statement: &Statement) -> bool {
    match statement {
        Statement::Query(query) => is_read_only_query(query),
        Statement::Explain { statement, .. } => is_read_only_statement(statement),
        Statement::ExplainTable { .. }
        | Statement::ShowTables { .. }
        | Statement::ShowColumns { .. }
        | Statement::ShowDatabases { .. }
        | Statement::ShowSchemas { .. }
        | Statement::ShowViews { .. }
        | Statement::ShowCreate { .. }
        | Statement::ShowFunctions { .. }
        | Statement::ShowVariable { .. }
        | Statement::ShowVariables { .. }
        | Statement::ShowStatus { .. }
        | Statement::ShowCollation { .. } => true,
        Statement::Pragma {
            name,
            value,
            is_eq: false,
        } => {
            if value.is_none() {
                return true;
            }
            let pragma_name = name
                .0
                .last()
                .map_or_else(String::new, ToString::to_string)
                .to_ascii_lowercase();
            matches!(
                pragma_name.as_str(),
                "table_info"
                    | "table_xinfo"
                    | "table_list"
                    | "index_list"
                    | "index_info"
                    | "index_xinfo"
                    | "foreign_key_list"
                    | "database_list"
                    | "collation_list"
                    | "function_list"
                    | "module_list"
                    | "pragma_list"
                    | "compile_options"
            )
        }
        _ => false,
    }
}

fn is_read_only_query(query: &Query) -> bool {
    if !query.locks.is_empty() {
        return false;
    }
    if let Some(with) = &query.with
        && !with
            .cte_tables
            .iter()
            .all(|cte| is_read_only_query(&cte.query))
    {
        return false;
    }
    is_read_only_set_expr(&query.body)
}

fn is_read_only_set_expr(expr: &SetExpr) -> bool {
    match expr {
        SetExpr::Select(select) => {
            if select.into.is_some() {
                return false;
            }
            select.from.iter().all(|table_with_joins| {
                is_read_only_table_factor(&table_with_joins.relation)
                    && table_with_joins
                        .joins
                        .iter()
                        .all(|join| is_read_only_table_factor(&join.relation))
            })
        }
        SetExpr::Query(query) => is_read_only_query(query),
        SetExpr::SetOperation { left, right, .. } => {
            is_read_only_set_expr(left) && is_read_only_set_expr(right)
        }
        SetExpr::Values(_) | SetExpr::Table(_) => true,
        SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) | SetExpr::Merge(_) => false,
    }
}

fn is_read_only_table_factor(factor: &TableFactor) -> bool {
    match factor {
        TableFactor::Derived { subquery, .. } => is_read_only_query(subquery),
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            is_read_only_table_factor(&table_with_joins.relation)
                && table_with_joins
                    .joins
                    .iter()
                    .all(|join| is_read_only_table_factor(&join.relation))
        }
        _ => true,
    }
}

/// Classification of a parsed SQL statement.
#[derive(Debug, Clone)]
pub enum StatementMetadata {
    /// Data Definition Language statement (e.g. `CREATE`, `ALTER`, `DROP`).
    DDL,
    /// Data Manipulation Language statement (e.g. `INSERT`, `UPDATE`, `DELETE`).
    DML,
    /// Query statement that returns rows (e.g. `SELECT`).
    Query,
    /// Any other or unrecognized statement.
    Unknown,
}

/// Connection to a data source.
#[async_trait]
pub trait Connection: Debug + Send + Sync {
    /// Returns the connection URL.
    fn url(&self) -> &String;

    /// Executes a SQL statement with the given parameters and returns the number of affected rows.
    ///
    /// # Errors
    ///
    /// Returns an error if the statement fails to execute.
    async fn execute(&mut self, sql: &str, params: &[&dyn ToSql]) -> Result<u64>;

    /// Executes a SQL query with the given parameters and returns a [`QueryResult`].
    ///
    /// # Errors
    ///
    /// Returns an error if the query fails to execute.
    async fn query(&mut self, sql: &str, params: &[&dyn ToSql]) -> Result<Box<dyn QueryResult>>;

    /// Closes the connection and releases any associated resources.
    ///
    /// # Errors
    ///
    /// Returns an error if closing the connection fails.
    async fn close(&mut self) -> Result<()> {
        Ok(())
    }

    /// Retrieves schema and table [`Metadata`] for the connected data source.
    ///
    /// # Errors
    ///
    /// Returns an error if metadata retrieval fails.
    async fn metadata(&mut self) -> Result<Metadata> {
        let dialect = self.dialect();
        let metadata = Metadata::with_dialect(dialect);
        Ok(metadata)
    }

    /// Returns the SQL [`Dialect`] used by this connection.
    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(GenericDialect)
    }

    /// Parses a SQL string and classifies it as [`StatementMetadata`].
    fn parse_sql(&self, sql: &str) -> StatementMetadata {
        let statements = Parser::parse_sql(self.dialect().as_ref(), sql).unwrap_or_default();

        if let Some(statement) = statements.first() {
            self.match_statement(statement)
        } else if sql.len() > 6
            && sql
                .get(..6)
                .is_some_and(|command| command.eq_ignore_ascii_case("select"))
        {
            StatementMetadata::Query
        } else {
            StatementMetadata::Unknown
        }
    }

    /// Classifies a parsed SQL [`Statement`] using the default mapping.
    fn default_match_statement(&self, statement: &Statement) -> StatementMetadata {
        match statement {
            Statement::CreateSchema { .. }
            | Statement::CreateDatabase { .. }
            | Statement::CreateView { .. }
            | Statement::CreateIndex(_)
            | Statement::CreateTable(_)
            | Statement::CreateSequence { .. }
            | Statement::AlterTable { .. }
            | Statement::AlterIndex { .. }
            | Statement::Drop { .. } => StatementMetadata::DDL,
            Statement::Query(_) => StatementMetadata::Query,
            Statement::Insert(_) | Statement::Update { .. } | Statement::Delete(_) => {
                StatementMetadata::DML
            }
            _ => StatementMetadata::Unknown,
        }
    }

    /// Classifies a parsed SQL [`Statement`], allowing drivers to customize statement detection.
    fn match_statement(&self, statement: &Statement) -> StatementMetadata {
        self.default_match_statement(statement)
    }

    /// Returns `true` if every statement in `sql` is permitted in read-only mode.
    fn is_read_only_sql(&self, sql: &str) -> bool {
        is_read_only_sql(self.dialect().as_ref(), sql)
    }
}

/// A [`Connection`] wrapper that caches [`Metadata`] with a one-minute TTL.
///
/// Cached metadata is invalidated whenever a [`StatementMetadata::DDL`] statement is executed via
/// [`Connection::execute`]. When metadata is fetched, primary keys and foreign keys are
/// automatically inferred using the configured locale.
#[derive(Debug)]
pub struct CachedMetadataConnection {
    connection: Box<dyn Connection>,
    locale: String,
    metadata: Option<Metadata>,
    timestamp: DateTime,
}

impl CachedMetadataConnection {
    /// Creates a new [`CachedMetadataConnection`] wrapping the given `connection`.
    #[must_use]
    pub fn new(connection: Box<dyn Connection>) -> Self {
        let now = Offset::UTC.to_datetime(Timestamp::now());
        Self {
            connection,
            locale: "en".to_string(),
            metadata: None,
            timestamp: now,
        }
    }

    /// Sets the locale used for table name inference (singularization/pluralization).
    pub fn set_locale<S: Into<String>>(&mut self, locale: S) {
        self.locale = locale.into();
    }
}

#[async_trait]
impl Connection for CachedMetadataConnection {
    fn url(&self) -> &String {
        self.connection.url()
    }

    async fn execute(&mut self, sql: &str, params: &[&dyn ToSql]) -> Result<u64> {
        if matches!(self.parse_sql(sql), StatementMetadata::DDL) {
            self.metadata = None;
        }

        self.connection.execute(sql, params).await
    }

    async fn metadata(&mut self) -> Result<Metadata> {
        let now = Offset::UTC.to_datetime(Timestamp::now());
        let timestamp = self.timestamp.checked_add(1.minute())?;

        if timestamp < now {
            self.metadata = None;
        }

        if let Some(metadata) = &self.metadata {
            Ok(metadata.clone())
        } else {
            let mut metadata = self.connection.metadata().await?;
            let language_profile = match language_profile(&self.locale) {
                Ok(profile) => profile,
                Err(_) => language_profile("en")?,
            };

            metadata.infer_primary_keys(language_profile);
            metadata.infer_foreign_keys(language_profile);
            self.metadata = Some(metadata.clone());
            self.timestamp = now;
            Ok(metadata)
        }
    }

    async fn query(&mut self, sql: &str, params: &[&dyn ToSql]) -> Result<Box<dyn QueryResult>> {
        self.connection.query(sql, params).await
    }

    async fn close(&mut self) -> Result<()> {
        self.connection.close().await
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        self.connection.dialect()
    }

    fn match_statement(&self, statement: &Statement) -> StatementMetadata {
        self.connection.match_statement(statement)
    }

    fn is_read_only_sql(&self, sql: &str) -> bool {
        self.connection.is_read_only_sql(sql)
    }
}

type MockExecuteFn = Box<dyn FnMut(&str, &[Value]) -> Result<u64> + Send + Sync>;
type MockQueryFn = Box<dyn FnMut(&str, &[Value]) -> Result<Box<dyn QueryResult>> + Send + Sync>;
type MockParseSqlFn = Box<dyn FnMut(&str) -> StatementMetadata + Send + Sync>;

/// A mock implementation of [`Connection`] for testing.
///
/// Supports setting expectations via `expect_*` methods with `.returning()` closures.
/// Execute and query expectations optionally support `.with()` for SQL matching.
pub struct MockConnection {
    url: String,
    execute_fn: Option<MockExecuteFn>,
    execute_sql: Option<String>,
    query_fn: Option<MockQueryFn>,
    close_fn: Option<Box<dyn FnMut() -> Result<()> + Send + Sync>>,
    metadata_fn: Option<Box<dyn FnMut() -> Result<Metadata> + Send + Sync>>,
    parse_sql_fn: std::sync::Mutex<Option<MockParseSqlFn>>,
}

impl Debug for MockConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockConnection").finish()
    }
}

/// Builder for setting an execute expectation on [`MockConnection`].
#[derive(Debug)]
pub struct MockExecuteExpectation<'a> {
    mock: &'a mut MockConnection,
    sql: Option<String>,
}

impl MockExecuteExpectation<'_> {
    /// Restrict this expectation to calls matching the given SQL.
    #[must_use]
    pub fn with(mut self, sql: &str, _params: Vec<Value>) -> Self {
        self.sql = Some(sql.to_string());
        self
    }

    /// Set the closure to call when the expectation is matched.
    pub fn returning<F>(self, f: F)
    where
        F: FnMut(&str, &[Value]) -> Result<u64> + Send + Sync + 'static,
    {
        self.mock.execute_fn = Some(Box::new(f));
        self.mock.execute_sql = self.sql;
    }
}

/// Builder for setting a query expectation on [`MockConnection`].
#[derive(Debug)]
pub struct MockQueryExpectation<'a> {
    mock: &'a mut MockConnection,
}

impl MockQueryExpectation<'_> {
    /// Set the closure to call when the expectation is matched.
    pub fn returning<F>(self, f: F)
    where
        F: FnMut(&str, &[Value]) -> Result<Box<dyn QueryResult>> + Send + Sync + 'static,
    {
        self.mock.query_fn = Some(Box::new(f));
    }
}

/// Builder for setting a close expectation on [`MockConnection`].
#[derive(Debug)]
pub struct MockCloseExpectation<'a> {
    mock: &'a mut MockConnection,
}

impl MockCloseExpectation<'_> {
    /// Set the closure to call when the expectation is matched.
    pub fn returning<F>(self, f: F)
    where
        F: FnMut() -> Result<()> + Send + Sync + 'static,
    {
        self.mock.close_fn = Some(Box::new(f));
    }
}

/// Builder for setting a metadata expectation on [`MockConnection`].
#[derive(Debug)]
pub struct MockMetadataExpectation<'a> {
    mock: &'a mut MockConnection,
}

impl MockMetadataExpectation<'_> {
    /// Ignored; provided for API compatibility.
    #[must_use]
    pub const fn with(self) -> Self {
        self
    }

    /// Set the closure to call when the expectation is matched.
    pub fn returning<F>(self, f: F)
    where
        F: FnMut() -> Result<Metadata> + Send + Sync + 'static,
    {
        self.mock.metadata_fn = Some(Box::new(f));
    }
}

/// Builder for setting a `parse_sql` expectation on [`MockConnection`].
#[derive(Debug)]
pub struct MockParseSqlExpectation<'a> {
    mock: &'a mut MockConnection,
}

impl MockParseSqlExpectation<'_> {
    /// Ignored; provided for API compatibility.
    #[must_use]
    pub fn with(self, _sql: impl Into<String>) -> Self {
        self
    }

    /// Set the closure to call when the expectation is matched.
    pub fn returning<F>(self, f: F)
    where
        F: FnMut(&str) -> StatementMetadata + Send + Sync + 'static,
    {
        let mut parse_sql_fn = self
            .mock
            .parse_sql_fn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *parse_sql_fn = Some(Box::new(f));
    }
}

impl MockConnection {
    /// Create a new mock with no expectations set.
    #[must_use]
    pub fn new() -> Self {
        Self {
            url: String::new(),
            execute_fn: None,
            execute_sql: None,
            query_fn: None,
            close_fn: None,
            metadata_fn: None,
            parse_sql_fn: std::sync::Mutex::new(None),
        }
    }

    /// Set an expectation for [`Connection::execute`].
    pub const fn expect_execute(&mut self) -> MockExecuteExpectation<'_> {
        MockExecuteExpectation {
            mock: self,
            sql: None,
        }
    }

    /// Set an expectation for [`Connection::query`].
    pub const fn expect_query(&mut self) -> MockQueryExpectation<'_> {
        MockQueryExpectation { mock: self }
    }

    /// Set an expectation for [`Connection::close`].
    pub const fn expect_close(&mut self) -> MockCloseExpectation<'_> {
        MockCloseExpectation { mock: self }
    }

    /// Set an expectation for [`Connection::metadata`].
    pub const fn expect_metadata(&mut self) -> MockMetadataExpectation<'_> {
        MockMetadataExpectation { mock: self }
    }

    /// Set an expectation for [`Connection::parse_sql`].
    pub const fn expect_parse_sql(&mut self) -> MockParseSqlExpectation<'_> {
        MockParseSqlExpectation { mock: self }
    }
}

impl Default for MockConnection {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl Connection for MockConnection {
    fn url(&self) -> &String {
        &self.url
    }

    async fn execute(&mut self, sql: &str, params: &[&dyn ToSql]) -> Result<u64> {
        let values: Vec<Value> = params.iter().copied().map(ToSql::to_value).collect();
        if let Some(expected_sql) = &self.execute_sql
            && sql != expected_sql
        {
            return Err(Error::ConversionError(format!(
                "MockConnection: expected SQL [{expected_sql}], received [{sql}]"
            )));
        }
        let f = self.execute_fn.as_mut().ok_or_else(|| {
            Error::ConversionError("MockConnection: execute called without expectation".to_string())
        })?;
        f(sql, &values)
    }

    async fn query(&mut self, sql: &str, params: &[&dyn ToSql]) -> Result<Box<dyn QueryResult>> {
        let values: Vec<Value> = params.iter().copied().map(ToSql::to_value).collect();
        let f = self.query_fn.as_mut().ok_or_else(|| {
            Error::ConversionError("MockConnection: query called without expectation".to_string())
        })?;
        f(sql, &values)
    }

    async fn close(&mut self) -> Result<()> {
        if let Some(f) = self.close_fn.as_mut() {
            f()
        } else {
            Ok(())
        }
    }

    async fn metadata(&mut self) -> Result<Metadata> {
        if let Some(f) = self.metadata_fn.as_mut() {
            f()
        } else {
            let dialect = self.dialect();
            let metadata = Metadata::with_dialect(dialect);
            Ok(metadata)
        }
    }

    fn parse_sql(&self, sql: &str) -> StatementMetadata {
        let mut parse_sql_fn = self
            .parse_sql_fn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(f) = parse_sql_fn.as_mut() {
            return f(sql);
        }
        drop(parse_sql_fn);

        let statements = Parser::parse_sql(self.dialect().as_ref(), sql).unwrap_or_default();

        if let Some(statement) = statements.first() {
            self.match_statement(statement)
        } else {
            let command = sql.get(..6).unwrap_or("");
            if command.to_lowercase() == "select" {
                StatementMetadata::Query
            } else {
                StatementMetadata::Unknown
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::Value;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn test_memory_query_result_new() {
        let columns = vec!["a".to_string()];
        let rows = vec![vec![Value::String("foo".to_string())]];

        let mut result = MemoryQueryResult::new(columns, rows);

        let columns = result.columns();
        let column = columns.first().expect("no column");
        assert_eq!(column, &"a".to_string());

        let row = result.next().await.expect("no row");
        let value = row.first().expect("no value");
        assert_eq!(value, &Value::String("foo".to_string()));
    }

    #[tokio::test]
    async fn test_limit_query_result() {
        let columns = vec!["id".to_string()];
        let rows = vec![
            vec![Value::I64(1)],
            vec![Value::I64(2)],
            vec![Value::I64(3)],
            vec![Value::I64(4)],
            vec![Value::I64(5)],
        ];
        let memory_result = MemoryQueryResult::new(columns, rows);
        let mut result = LimitQueryResult::new(Box::new(memory_result), 2);

        let columns = result.columns();
        let column = columns.first().expect("no column");
        assert_eq!(column, &"id".to_string());

        let mut data: Vec<String> = Vec::new();
        while let Some(row) = result.next().await {
            let value = row.first().expect("no value");
            data.push(value.to_string());
        }

        assert_eq!(data, ["1".to_string(), "2".to_string()]);
    }

    #[tokio::test]
    async fn test_limit_query_result_limit_exceeds_rows() {
        let columns = vec!["id".to_string()];
        let rows = vec![vec![Value::I64(1)]];
        let memory_result = MemoryQueryResult::new(columns, rows);
        let mut result = LimitQueryResult::new(Box::new(memory_result), 100);

        let columns = result.columns();
        let column = columns.first().expect("no column");
        assert_eq!(column, &"id".to_string());

        let mut data: Vec<String> = Vec::new();
        while let Some(row) = result.next().await {
            let value = row.first().expect("no value");
            data.push(value.to_string());
        }

        assert_eq!(data, ["1".to_string()]);
    }

    #[tokio::test]
    async fn test_mock_connection_missing_expectations() {
        let mut connection = MockConnection::new();
        assert!(connection.execute("SELECT 1", &[]).await.is_err());
        assert!(connection.query("SELECT 1", &[]).await.is_err());
        assert!(matches!(
            connection.parse_sql("sel"),
            StatementMetadata::Unknown
        ));
    }

    #[derive(Debug, PartialEq)]
    struct SampleConnection {
        url: String,
    }
    #[async_trait]
    impl Connection for SampleConnection {
        fn url(&self) -> &String {
            &self.url
        }

        async fn execute(&mut self, _sql: &str, _params: &[&dyn ToSql]) -> Result<u64> {
            Ok(0)
        }

        async fn metadata(&mut self) -> Result<Metadata> {
            Ok(Metadata::default())
        }

        async fn query(
            &mut self,
            _sql: &str,
            _params: &[&dyn ToSql],
        ) -> Result<Box<dyn QueryResult>> {
            Ok(Box::new(MemoryQueryResult::new(vec![], vec![])))
        }

        async fn close(&mut self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_default_parse_sql() {
        let connection = SampleConnection {
            url: "test".to_string(),
        };
        let ddl_queries = vec![
            "CREATE TABLE users (id INT, name VARCHAR(255))",
            "ALTER TABLE products ADD COLUMN price DECIMAL(10, 2)",
            "DROP VIEW old_view",
            "CREATE INDEX idx_user_name ON users (name)",
        ];

        for query in ddl_queries {
            let result = connection.parse_sql(query);
            assert!(matches!(result, StatementMetadata::DDL));
        }

        let select_queries = vec![
            "SELECT * FROM users",
            "SELECT id, name FROM products WHERE price > 100",
            "SELECT COUNT(*) FROM orders GROUP BY status",
        ];

        for query in select_queries {
            let result = connection.parse_sql(query);
            assert!(matches!(result, StatementMetadata::Query));
        }

        let data_manipulation_queries = vec![
            "INSERT INTO users (id, name) VALUES (1, 'John')",
            "UPDATE products SET price = 99.99 WHERE id = 1",
            "DELETE FROM orders WHERE status = 'cancelled'",
        ];

        for query in data_manipulation_queries {
            let result = connection.parse_sql(query);
            assert!(matches!(result, StatementMetadata::DML));
        }

        let session_queries = vec![
            "SET SESSION timezone = 'UTC'",
            "SET TRANSACTION ISOLATION LEVEL READ COMMITTED",
            "START TRANSACTION",
            "COMMIT",
            "ROLLBACK",
        ];

        for query in session_queries {
            let result = connection.parse_sql(query);
            assert!(matches!(result, StatementMetadata::Unknown));
        }

        let invalid_queries = vec!["UPDATE", "INSERT IN table", "DROP"];

        for query in invalid_queries {
            let result = connection.parse_sql(query);
            assert!(matches!(result, StatementMetadata::Unknown));
        }
    }

    #[test]
    fn test_convert_to_numbered_placeholders() {
        assert_eq!(
            convert_to_numbered_placeholders("SELECT * FROM users WHERE id = ? AND name = ?"),
            "SELECT * FROM users WHERE id = $1 AND name = $2"
        );
    }

    #[test]
    fn test_convert_to_numbered_placeholders_no_params() {
        assert_eq!(
            convert_to_numbered_placeholders("SELECT * FROM users"),
            "SELECT * FROM users"
        );
    }

    #[test]
    fn test_convert_to_numbered_placeholders_in_string_literal() {
        assert_eq!(
            convert_to_numbered_placeholders("SELECT * FROM users WHERE name = '?' AND id = ?"),
            "SELECT * FROM users WHERE name = '?' AND id = $1"
        );
    }

    #[test]
    fn test_convert_to_numbered_placeholders_in_quoted_identifier() {
        assert_eq!(
            convert_to_numbered_placeholders(r#"SELECT * FROM "table?" WHERE id = ?"#),
            r#"SELECT * FROM "table?" WHERE id = $1"#
        );
    }

    #[test]
    fn test_convert_to_at_placeholders() {
        assert_eq!(
            convert_to_at_placeholders("SELECT * FROM users WHERE id = ? AND name = ?"),
            "SELECT * FROM users WHERE id = @P1 AND name = @P2"
        );
    }

    #[test]
    fn test_convert_to_at_placeholders_no_params() {
        assert_eq!(
            convert_to_at_placeholders("SELECT * FROM users"),
            "SELECT * FROM users"
        );
    }

    #[test]
    fn test_convert_to_at_placeholders_in_string_literal() {
        assert_eq!(
            convert_to_at_placeholders("SELECT * FROM users WHERE name = '?' AND id = ?"),
            "SELECT * FROM users WHERE name = '?' AND id = @P1"
        );
    }

    #[test]
    fn test_convert_to_at_placeholders_in_quoted_identifier() {
        assert_eq!(
            convert_to_at_placeholders(r#"SELECT * FROM "table?" WHERE id = ?"#),
            r#"SELECT * FROM "table?" WHERE id = @P1"#
        );
    }

    fn counting_cached_connection() -> (CachedMetadataConnection, Arc<AtomicUsize>) {
        let fetches = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&fetches);
        let mut mock = MockConnection::new();
        mock.expect_metadata().returning(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            Ok(Metadata::default())
        });
        (CachedMetadataConnection::new(Box::new(mock)), fetches)
    }

    fn minutes_ago(minutes: i64) -> DateTime {
        Offset::UTC
            .to_datetime(Timestamp::now())
            .checked_sub(minutes.minutes())
            .expect("valid datetime")
    }

    #[tokio::test]
    async fn test_cached_metadata_reused_after_connection_older_than_ttl() -> Result<()> {
        let (mut connection, fetches) = counting_cached_connection();
        // Simulate a connection that was opened longer ago than the cache TTL
        connection.timestamp = minutes_ago(5);

        let _ = connection.metadata().await?;
        let _ = connection.metadata().await?;
        let _ = connection.metadata().await?;

        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_cached_metadata_refreshed_after_ttl() -> Result<()> {
        let (mut connection, fetches) = counting_cached_connection();

        let _ = connection.metadata().await?;
        connection.timestamp = minutes_ago(5);
        let _ = connection.metadata().await?;
        let _ = connection.metadata().await?;

        assert_eq!(fetches.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn test_limit_query_result_truncated_flag() {
        let columns = vec!["id".to_string()];
        let rows = vec![
            vec![Value::I64(1)],
            vec![Value::I64(2)],
            vec![Value::I64(3)],
        ];
        let mut truncated_result =
            LimitQueryResult::new(Box::new(MemoryQueryResult::new(columns.clone(), rows)), 2);
        while truncated_result.next().await.is_some() {}
        assert!(truncated_result.truncated());

        let exact_rows = vec![vec![Value::I64(1)], vec![Value::I64(2)]];
        let mut exact_result =
            LimitQueryResult::new(Box::new(MemoryQueryResult::new(columns, exact_rows)), 2);
        while exact_result.next().await.is_some() {}
        assert!(!exact_result.truncated());
    }

    #[test]
    fn test_is_read_only_sql() {
        let pg_dialect = sqlparser::dialect::PostgreSqlDialect {};
        let sqlite_dialect = sqlparser::dialect::SQLiteDialect {};

        let allowed = [
            "SELECT 1",
            "SELECT * FROM users WHERE id = 1",
            "WITH cte AS (SELECT id FROM users) SELECT * FROM cte",
            "SELECT id FROM a UNION ALL SELECT id FROM b",
            "EXPLAIN SELECT * FROM users",
            "EXPLAIN ANALYZE SELECT * FROM users",
            "SHOW TABLES",
            "SELECT * FROM (SELECT 1 AS x) sub",
        ];
        for sql in allowed {
            assert!(
                is_read_only_sql(&pg_dialect, sql),
                "expected read-only to allow: {sql}"
            );
        }

        assert!(is_read_only_sql(
            &sqlite_dialect,
            "PRAGMA table_info('users')"
        ));
        assert!(is_read_only_sql(&sqlite_dialect, "PRAGMA journal_mode"));
        assert!(!is_read_only_sql(
            &sqlite_dialect,
            "PRAGMA journal_mode = 'WAL'"
        ));
        assert!(!is_read_only_sql(
            &sqlite_dialect,
            "PRAGMA journal_mode('WAL')"
        ));

        let blocked = [
            "",
            "   ",
            "INSERT INTO users (id) VALUES (1)",
            "UPDATE users SET name = 'x'",
            "DELETE FROM users",
            "CREATE TABLE t (id INT)",
            "DROP TABLE users",
            "ALTER TABLE users ADD COLUMN age INT",
            "TRUNCATE TABLE users",
            "SELECT 1; DROP TABLE users",
            "WITH d AS (DELETE FROM users RETURNING *) SELECT * FROM d",
            "SELECT * INTO backup_users FROM users",
            "SELECT * FROM users FOR UPDATE",
            "EXPLAIN ANALYZE DELETE FROM users",
            "COPY users TO STDOUT",
            "NOT VALID SQL ???",
        ];
        for sql in blocked {
            assert!(
                !is_read_only_sql(&pg_dialect, sql),
                "expected read-only to block: {sql}"
            );
        }
    }
}
