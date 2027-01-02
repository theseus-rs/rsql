use crate::error::{Error, Result};
use crate::metadata::Metadata;
use crate::result::{BoxQueryResult, QueryResultExt, TypedQueryResult};
use crate::row::FromRow;
use crate::schema::ResultSchema;
use crate::statement::Statement;
use crate::to_sql::Params;
use crate::value::{Value, ValueRef};
use jiff::civil::DateTime;
use jiff::tz::Offset;
use jiff::{Span, Timestamp, ToSpan};
use std::borrow::Cow;
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

#[cfg(feature = "metadata-inference")]
use i18n_inflector::language_profile;
#[cfg(feature = "sql-parse")]
use sqlparser::ast::{Query, SetExpr, Statement as SqlStatement, TableFactor};
#[cfg(feature = "sql-parse")]
use sqlparser::dialect::{Dialect, GenericDialect};
#[cfg(feature = "sql-parse")]
use sqlparser::parser::Parser;

/// Boxed `Send` future alias used on the dyn-erased [`Connection`], [`Transaction`], and
/// [`Driver`](crate::Driver) traits.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Convert `?` placeholders to numbered `$1, $2, ...` placeholders for PostgreSQL.
///
/// Preserves single-quoted strings (including `''` and PostgreSQL `E'...'` backslash escapes),
/// double-quoted identifiers (`""`), `--` line comments, nested `/* ... */` block comments,
/// dollar-quoted strings (`$$...$$` / `$tag$...$tag$`), and PostgreSQL JSONB operators
/// (`?|`, `?&`, `??` unescaped to `?`, and infix `?` following value expressions).
///
/// Returns [`Cow::Borrowed`] with zero heap allocation when `sql` needs no modification.
#[must_use]
pub fn convert_to_numbered_placeholders(sql: &str) -> Cow<'_, str> {
    convert_question_marks(sql, "$", true)
}

/// Convert `?` placeholders to numbered `@P1, @P2, ...` placeholders for SQL Server.
///
/// Preserves single-quoted strings (`''`), double-quoted identifiers (`""`), `--` line comments,
/// nested `/* ... */` block comments, and dollar-quoted strings.
///
/// Returns [`Cow::Borrowed`] with zero heap allocation when `sql` needs no modification.
#[must_use]
pub fn convert_to_at_placeholders(sql: &str) -> Cow<'_, str> {
    convert_question_marks(sql, "@P", false)
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PrevToken {
    ExpectsExpr,
    ValueExpr,
}

fn parse_dollar_tag(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    let next = *bytes.get(start + 1)?;
    if next == b'$' {
        return Some(start + 2);
    }
    if !(next.is_ascii_alphabetic() || next == b'_' || next >= 0x80) {
        return None;
    }
    let mut j = start + 2;
    while let Some(&b) = bytes.get(j) {
        if b == b'$' {
            return Some(j + 1);
        }
        if b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80 {
            j += 1;
        } else {
            return None;
        }
    }
    None
}

fn is_expr_introducing_keyword(word: &str) -> bool {
    const KEYWORDS: &[&str] = &[
        "ALL",
        "AND",
        "ANY",
        "ARRAY",
        "AS",
        "AT",
        "BETWEEN",
        "BOTH",
        "BY",
        "CASE",
        "CAST",
        "COLLATE",
        "DEFAULT",
        "DELETE",
        "DISTINCT",
        "DO",
        "ELSE",
        "ESCAPE",
        "EXISTS",
        "FETCH",
        "FILTER",
        "FIRST",
        "FOR",
        "FROM",
        "GLOB",
        "GROUP",
        "HAVING",
        "ILIKE",
        "IN",
        "INSERT",
        "INTERVAL",
        "INTO",
        "IS",
        "JOIN",
        "LATERAL",
        "LEADING",
        "LIKE",
        "LIMIT",
        "MATCH",
        "NEXT",
        "NOT",
        "OF",
        "OFFSET",
        "ON",
        "OR",
        "ORDER",
        "OVER",
        "PARTITION",
        "PASSING",
        "PLACING",
        "REGEXP",
        "RETURN",
        "RETURNING",
        "RLIKE",
        "ROW",
        "SELECT",
        "SET",
        "SIMILAR",
        "SOME",
        "THEN",
        "TO",
        "TRAILING",
        "UPDATE",
        "USING",
        "VALUE",
        "VALUES",
        "WHEN",
        "WHERE",
        "WITHIN",
        "XOR",
        "ZONE",
    ];
    KEYWORDS.iter().any(|kw| kw.eq_ignore_ascii_case(word))
}

fn scan_single_quoted(bytes: &[u8], start: usize, backslash_escape: bool) -> usize {
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        if backslash_escape && b == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_double_quoted(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        if b == b'"' {
            if bytes.get(i + 1) == Some(&b'"') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 2;
    let mut depth = 1u32;
    while i < bytes.len() && depth > 0 {
        match (bytes.get(i), bytes.get(i + 1)) {
            (Some(b'/'), Some(b'*')) => {
                depth += 1;
                i += 2;
            }
            (Some(b'*'), Some(b'/')) => {
                depth -= 1;
                i += 2;
            }
            _ => i += 1,
        }
    }
    i
}

fn scan_dollar_quoted(bytes: &[u8], start: usize, tag_end: usize) -> usize {
    let Some(tag) = bytes.get(start..tag_end) else {
        return bytes.len();
    };
    let tag_len = tag.len();
    let mut k = tag_end;
    while k + tag_len <= bytes.len() {
        if bytes.get(k..k + tag_len) == Some(tag) {
            return k + tag_len;
        }
        k += 1;
    }
    bytes.len()
}

fn scan_line_comment(bytes: &[u8], start: usize) -> usize {
    let mut end = start + 2;
    while let Some(&c) = bytes.get(end) {
        end += 1;
        if c == b'\n' {
            break;
        }
    }
    end
}

fn scan_dollar_token(bytes: &[u8], start: usize) -> (usize, PrevToken) {
    if let Some(tag_end) = parse_dollar_tag(bytes, start) {
        return (
            scan_dollar_quoted(bytes, start, tag_end),
            PrevToken::ValueExpr,
        );
    }
    let mut end = start + 1;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    let token = if end > start + 1 {
        PrevToken::ValueExpr
    } else {
        PrevToken::ExpectsExpr
    };
    (end, token)
}

fn scan_word_or_escape_str(
    sql: &str,
    bytes: &[u8],
    start: usize,
    postgres_mode: bool,
) -> (usize, PrevToken) {
    let first = bytes.get(start).copied().unwrap_or_default();
    if postgres_mode && (first == b'E' || first == b'e') && bytes.get(start + 1) == Some(&b'\'') {
        return (
            scan_single_quoted(bytes, start + 1, true),
            PrevToken::ValueExpr,
        );
    }
    let mut end = start + 1;
    while bytes
        .get(end)
        .is_some_and(|&ch| ch.is_ascii_alphanumeric() || ch == b'_' || ch >= 0x80)
    {
        end += 1;
    }
    let token = sql.get(start..end).map_or(PrevToken::ValueExpr, |word| {
        if is_expr_introducing_keyword(word) {
            PrevToken::ExpectsExpr
        } else {
            PrevToken::ValueExpr
        }
    });
    (end, token)
}

struct PlaceholderRewriter<'a> {
    prefix: &'a str,
    postgres_mode: bool,
    param_index: u32,
    modified: bool,
    result: String,
}

impl PlaceholderRewriter<'_> {
    fn push_question_mark(
        &mut self,
        bytes: &[u8],
        i: usize,
        prev_token: PrevToken,
    ) -> (usize, PrevToken) {
        if self.postgres_mode {
            match bytes.get(i + 1) {
                Some(&op @ (b'|' | b'&')) => {
                    self.result.push('?');
                    self.result.push(char::from(op));
                    return (i + 2, PrevToken::ExpectsExpr);
                }
                Some(b'?') => {
                    self.result.push('?');
                    self.modified = true;
                    return (i + 2, PrevToken::ExpectsExpr);
                }
                _ if prev_token == PrevToken::ValueExpr => {
                    self.result.push('?');
                    return (i + 1, PrevToken::ExpectsExpr);
                }
                _ => {}
            }
        }
        self.modified = true;
        self.param_index += 1;
        self.result.push_str(self.prefix);
        let mut buf = itoa::Buffer::new();
        self.result.push_str(buf.format(self.param_index));
        (i + 1, PrevToken::ValueExpr)
    }
}

fn convert_question_marks<'a>(sql: &'a str, prefix: &str, postgres_mode: bool) -> Cow<'a, str> {
    if !sql.contains('?') {
        return Cow::Borrowed(sql);
    }

    let bytes = sql.as_bytes();
    let mut state = PlaceholderRewriter {
        prefix,
        postgres_mode,
        param_index: 0,
        modified: false,
        result: String::with_capacity(sql.len() + 16),
    };
    let mut prev_token = PrevToken::ExpectsExpr;
    let mut i = 0usize;

    while let Some(&b) = bytes.get(i) {
        let (end, next_token) = match b {
            b'\'' => (scan_single_quoted(bytes, i, false), PrevToken::ValueExpr),
            b'"' => (scan_double_quoted(bytes, i), PrevToken::ValueExpr),
            b'-' if bytes.get(i + 1) == Some(&b'-') => (scan_line_comment(bytes, i), prev_token),
            b'/' if bytes.get(i + 1) == Some(&b'*') => (scan_block_comment(bytes, i), prev_token),
            b'$' => scan_dollar_token(bytes, i),
            b'?' => {
                let (next_i, tok) = state.push_question_mark(bytes, i, prev_token);
                prev_token = tok;
                i = next_i;
                continue;
            }
            c if c.is_ascii_whitespace() => (i + 1, prev_token),
            b')' | b']' => (i + 1, PrevToken::ValueExpr),
            c if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 => {
                scan_word_or_escape_str(sql, bytes, i, postgres_mode)
            }
            c if c.is_ascii_digit() => {
                let mut end = i + 1;
                while bytes
                    .get(end)
                    .is_some_and(|&ch| ch.is_ascii_alphanumeric() || ch == b'.')
                {
                    end += 1;
                }
                (end, PrevToken::ValueExpr)
            }
            _ => (i + 1, PrevToken::ExpectsExpr),
        };
        state.result.push_str(sql.get(i..end).unwrap_or_default());
        prev_token = next_token;
        i = end;
    }

    if state.modified {
        Cow::Owned(state.result)
    } else {
        Cow::Borrowed(sql)
    }
}

/// Returns `true` if `sql` parses cleanly under `dialect` and every statement is read-only.
///
/// Rejects DML, DDL, data-modifying CTEs, `SELECT ... INTO`, locking clauses, `COPY`, `ATTACH`,
/// `PRAGMA` assignments, multi-statement writes, and unparseable SQL.
#[cfg(feature = "sql-parse")]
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

#[cfg(feature = "sql-parse")]
fn is_read_only_statement(statement: &SqlStatement) -> bool {
    match statement {
        SqlStatement::Query(query) => is_read_only_query(query),
        SqlStatement::Explain { statement, .. } => is_read_only_statement(statement),
        SqlStatement::ExplainTable { .. }
        | SqlStatement::ShowTables { .. }
        | SqlStatement::ShowColumns { .. }
        | SqlStatement::ShowDatabases { .. }
        | SqlStatement::ShowSchemas { .. }
        | SqlStatement::ShowViews { .. }
        | SqlStatement::ShowCreate { .. }
        | SqlStatement::ShowFunctions { .. }
        | SqlStatement::ShowVariable { .. }
        | SqlStatement::ShowVariables { .. }
        | SqlStatement::ShowStatus { .. }
        | SqlStatement::ShowCollation { .. } => true,
        SqlStatement::Pragma {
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

#[cfg(feature = "sql-parse")]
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

#[cfg(feature = "sql-parse")]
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

#[cfg(feature = "sql-parse")]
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
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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

/// Default SQL statement classification helper shared by drivers.
#[cfg(feature = "sql-parse")]
#[must_use]
pub const fn default_match_statement(statement: &SqlStatement) -> StatementMetadata {
    match statement {
        SqlStatement::CreateSchema { .. }
        | SqlStatement::CreateDatabase { .. }
        | SqlStatement::CreateView { .. }
        | SqlStatement::CreateIndex(_)
        | SqlStatement::CreateTable(_)
        | SqlStatement::CreateSequence { .. }
        | SqlStatement::AlterTable { .. }
        | SqlStatement::AlterIndex { .. }
        | SqlStatement::Drop { .. } => StatementMetadata::DDL,
        SqlStatement::Query(_) => StatementMetadata::Query,
        SqlStatement::Insert(_) | SqlStatement::Update { .. } | SqlStatement::Delete(_) => {
            StatementMetadata::DML
        }
        _ => StatementMetadata::Unknown,
    }
}

/// Validates a SQL savepoint identifier (`[A-Za-z_][A-Za-z0-9_]*`) to prevent SQL injection
/// when issuing `SAVEPOINT` / `RELEASE SAVEPOINT` / `ROLLBACK TO SAVEPOINT` commands.
///
/// # Errors
/// Returns [`ErrorKind::ConversionError`](crate::ErrorKind::ConversionError) if `name` is empty
/// or contains disallowed characters.
pub fn validate_savepoint_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(Error::conversion("savepoint name cannot be empty"));
    };
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(Error::conversion(format!(
            "invalid savepoint name '{name}': must match [A-Za-z_][A-Za-z0-9_]*"
        )));
    }
    Ok(())
}

/// Zero-boxing concrete database transaction trait for static/generic service consumers.
///
/// Dropping a [`TypedTransaction`] without calling [`TypedTransaction::commit`] or
/// [`TypedTransaction::rollback`] must roll back (or mark the parent connection dirty via
/// [`TypedConnection::mark_dirty`] so [`PooledConnection`](crate::PooledConnection) cleans up or
/// evicts it on return).
pub trait TypedTransaction: Debug + Send {
    /// Concrete streaming query result type borrowing this transaction.
    type QueryResult<'t>: TypedQueryResult + Unpin + 't
    where
        Self: 't;

    /// Executes a SQL statement with zero-copy borrowed [`ValueRef`] parameters inside this
    /// transaction.
    fn execute_refs<'t, 'p>(
        &'t mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<u64>> + Send
    where
        't: 'p;

    /// Executes a SQL query with zero-copy borrowed [`ValueRef`] parameters inside this
    /// transaction.
    fn query_refs<'t, 'p>(
        &'t mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<Self::QueryResult<'t>>> + Send
    where
        't: 'p;

    /// Prepares a SQL statement on the transactional connection.
    fn prepare<'t, 'p>(&'t mut self, sql: &'p str) -> impl Future<Output = Result<Statement>> + Send
    where
        't: 'p,
    {
        async move { Ok(Statement::new(sql, ResultSchema::empty())) }
    }

    /// Executes a previously prepared [`Statement`] inside this transaction.
    fn execute_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<u64>> + Send
    where
        't: 'p,
    {
        async move { self.execute_refs(stmt.sql(), params).await }
    }

    /// Queries a previously prepared [`Statement`] inside this transaction.
    fn query_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<Self::QueryResult<'t>>> + Send
    where
        't: 'p,
    {
        async move { self.query_refs(stmt.sql(), params).await }
    }

    /// Creates a named savepoint within this transaction.
    fn savepoint<'t, 'p>(&'t mut self, name: &'p str) -> impl Future<Output = Result<()>> + Send
    where
        't: 'p,
    {
        async move {
            validate_savepoint_name(name)?;
            let sql = format!("SAVEPOINT {name}");
            let _ = self.execute_refs(&sql, &[]).await?;
            Ok(())
        }
    }

    /// Releases a previously created savepoint.
    fn release_savepoint<'t, 'p>(
        &'t mut self,
        name: &'p str,
    ) -> impl Future<Output = Result<()>> + Send
    where
        't: 'p,
    {
        async move {
            validate_savepoint_name(name)?;
            let sql = format!("RELEASE SAVEPOINT {name}");
            let _ = self.execute_refs(&sql, &[]).await?;
            Ok(())
        }
    }

    /// Rolls back changes made since the named savepoint without ending the outer transaction.
    fn rollback_to_savepoint<'t, 'p>(
        &'t mut self,
        name: &'p str,
    ) -> impl Future<Output = Result<()>> + Send
    where
        't: 'p,
    {
        async move {
            validate_savepoint_name(name)?;
            let sql = format!("ROLLBACK TO SAVEPOINT {name}");
            let _ = self.execute_refs(&sql, &[]).await?;
            Ok(())
        }
    }

    /// Commits the transaction.
    fn commit(self) -> impl Future<Output = Result<()>> + Send;

    /// Explicitly rolls back the transaction.
    fn rollback(self) -> impl Future<Output = Result<()>> + Send;
}

/// Ergonomic extension methods on concrete [`TypedTransaction`]s (zero boxing, zero vtables).
pub trait TypedTransactionExt: TypedTransaction {
    /// Executes a SQL statement with zero-copy [`Params`] inside this transaction.
    fn execute<'t, 'p, P>(
        &'t mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<u64>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.execute_refs(sql, refs.as_ref()).await
        }
    }

    /// Executes a SQL query with zero-copy [`Params`] inside this transaction.
    fn query<'t, 'p, P>(
        &'t mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<Self::QueryResult<'t>>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.query_refs(sql, refs.as_ref()).await
        }
    }

    /// Executes a previously prepared [`Statement`] with zero-copy [`Params`].
    fn execute_prepared<'t, 'p, P>(
        &'t mut self,
        stmt: &'p Statement,
        params: P,
    ) -> impl Future<Output = Result<u64>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.execute_prepared_refs(stmt, refs.as_ref()).await
        }
    }

    /// Queries a previously prepared [`Statement`] with zero-copy [`Params`].
    fn query_prepared<'t, 'p, P>(
        &'t mut self,
        stmt: &'p Statement,
        params: P,
    ) -> impl Future<Output = Result<Self::QueryResult<'t>>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.query_prepared_refs(stmt, refs.as_ref()).await
        }
    }

    /// Executes a query inside this transaction and decodes all rows into `Vec<T>`.
    fn query_as<'t, 'p, T, P>(
        &'t mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<Vec<T>>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut result = self.query(sql, params).await?;
            result.fetch_all_as::<T>().await
        }
    }

    /// Executes a query inside this transaction and decodes the first row into `T`.
    fn query_one_as<'t, 'p, T, P>(
        &'t mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<T>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut result = self.query(sql, params).await?;
            result.fetch_one_as::<T>().await
        }
    }

    /// Executes a query inside this transaction and decodes the first row into `Option<T>`.
    fn query_optional_as<'t, 'p, T, P>(
        &'t mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<Option<T>>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut result = self.query(sql, params).await?;
            result.fetch_optional_as::<T>().await
        }
    }
}

impl<T: TypedTransaction + ?Sized> TypedTransactionExt for T {}

/// Dyn-compatible active database transaction.
///
/// Dropping a [`Transaction`] without calling [`Transaction::commit`] or [`Transaction::rollback`]
/// rolls back (or flags the parent connection dirty so [`PooledConnection`](crate::PooledConnection)
/// cleans up or evicts it on return).
pub trait Transaction: Debug + Send {
    /// Executes a SQL statement with zero-copy [`ValueRef`] parameters inside this transaction.
    fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p;

    /// Executes a SQL query with zero-copy [`ValueRef`] parameters inside this transaction.
    fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p;

    /// Prepares a SQL statement on the transactional connection.
    fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<Statement>>
    where
        'c: 'p;

    /// Executes a prepared statement inside this transaction.
    fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p;

    /// Queries a prepared statement inside this transaction.
    fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p;

    /// Creates a named savepoint within this transaction.
    fn savepoint<'c, 'p>(&'c mut self, name: &'p str) -> BoxFuture<'p, Result<()>>
    where
        'c: 'p,
    {
        Box::pin(async move {
            validate_savepoint_name(name)?;
            let sql = format!("SAVEPOINT {name}");
            let _ = self.execute_refs(&sql, &[]).await?;
            Ok(())
        })
    }

    /// Releases a previously created savepoint.
    fn release_savepoint<'c, 'p>(&'c mut self, name: &'p str) -> BoxFuture<'p, Result<()>>
    where
        'c: 'p,
    {
        Box::pin(async move {
            validate_savepoint_name(name)?;
            let sql = format!("RELEASE SAVEPOINT {name}");
            let _ = self.execute_refs(&sql, &[]).await?;
            Ok(())
        })
    }

    /// Rolls back changes made since the named savepoint without ending the outer transaction.
    fn rollback_to_savepoint<'c, 'p>(&'c mut self, name: &'p str) -> BoxFuture<'p, Result<()>>
    where
        'c: 'p,
    {
        Box::pin(async move {
            validate_savepoint_name(name)?;
            let sql = format!("ROLLBACK TO SAVEPOINT {name}");
            let _ = self.execute_refs(&sql, &[]).await?;
            Ok(())
        })
    }

    /// Commits the transaction.
    fn commit<'a>(self: Box<Self>) -> BoxFuture<'a, Result<()>>
    where
        Self: 'a;

    /// Explicitly rolls back the transaction.
    fn rollback<'a>(self: Box<Self>) -> BoxFuture<'a, Result<()>>
    where
        Self: 'a;
}

/// Ergonomic extension methods on [`Transaction`] (and `Box<dyn Transaction>`).
pub trait TransactionExt: Transaction {
    /// Executes a SQL statement with zero-copy [`Params`] inside this transaction.
    fn execute<'t, 'p, P>(
        &'t mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<u64>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.execute_refs(sql, refs.as_ref()).await
        }
    }

    /// Executes a SQL query with zero-copy [`Params`] inside this transaction.
    fn query<'t, 'p, P>(
        &'t mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<BoxQueryResult<'t>>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.query_refs(sql, refs.as_ref()).await
        }
    }

    /// Executes a previously prepared [`Statement`] with zero-copy [`Params`].
    fn execute_prepared<'t, 'p, P>(
        &'t mut self,
        stmt: &'p Statement,
        params: P,
    ) -> impl Future<Output = Result<u64>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.execute_prepared_refs(stmt, refs.as_ref()).await
        }
    }

    /// Queries a previously prepared [`Statement`] with zero-copy [`Params`].
    fn query_prepared<'t, 'p, P>(
        &'t mut self,
        stmt: &'p Statement,
        params: P,
    ) -> impl Future<Output = Result<BoxQueryResult<'t>>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.query_prepared_refs(stmt, refs.as_ref()).await
        }
    }

    /// Executes a query inside this transaction and decodes all rows into `Vec<T>`.
    fn query_as<'t, 'p, T, P>(
        &'t mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<Vec<T>>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut result = self.query(sql, params).await?;
            result.fetch_all_as::<T>().await
        }
    }

    /// Executes a query inside this transaction and decodes the first row into `T`.
    fn query_one_as<'t, 'p, T, P>(
        &'t mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<T>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut result = self.query(sql, params).await?;
            result.fetch_one_as::<T>().await
        }
    }

    /// Executes a query inside this transaction and decodes the first row into `Option<T>`.
    fn query_optional_as<'t, 'p, T, P>(
        &'t mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<Option<T>>> + Send
    where
        't: 'p,
        P: Params + Send + 'p,
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut result = self.query(sql, params).await?;
            result.fetch_optional_as::<T>().await
        }
    }
}

impl<T: Transaction + ?Sized> TransactionExt for T {}

/// Blanket adapter exposing any concrete [`TypedTransaction`] as a dyn [`Transaction`].
#[derive(Debug)]
pub struct DynTransaction<T>(pub T);

impl<T> DynTransaction<T> {
    /// Wraps a concrete [`TypedTransaction`].
    #[must_use]
    pub const fn new(inner: T) -> Self {
        Self(inner)
    }
}

impl<T: TypedTransaction> Transaction for DynTransaction<T> {
    fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        Box::pin(self.0.execute_refs(sql, params))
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
            let res = self.0.query_refs(sql, params).await?;
            let boxed: BoxQueryResult<'c> = Box::pin(res);
            Ok(boxed)
        })
    }

    fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<Statement>>
    where
        'c: 'p,
    {
        Box::pin(self.0.prepare(sql))
    }

    fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        Box::pin(self.0.execute_prepared_refs(stmt, params))
    }

    fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p,
    {
        Box::pin(async move {
            let res = self.0.query_prepared_refs(stmt, params).await?;
            let boxed: BoxQueryResult<'c> = Box::pin(res);
            Ok(boxed)
        })
    }

    fn savepoint<'c, 'p>(&'c mut self, name: &'p str) -> BoxFuture<'p, Result<()>>
    where
        'c: 'p,
    {
        Box::pin(self.0.savepoint(name))
    }

    fn release_savepoint<'c, 'p>(&'c mut self, name: &'p str) -> BoxFuture<'p, Result<()>>
    where
        'c: 'p,
    {
        Box::pin(self.0.release_savepoint(name))
    }

    fn rollback_to_savepoint<'c, 'p>(&'c mut self, name: &'p str) -> BoxFuture<'p, Result<()>>
    where
        'c: 'p,
    {
        Box::pin(self.0.rollback_to_savepoint(name))
    }

    fn commit<'a>(self: Box<Self>) -> BoxFuture<'a, Result<()>>
    where
        Self: 'a,
    {
        Box::pin((*self).0.commit())
    }

    fn rollback<'a>(self: Box<Self>) -> BoxFuture<'a, Result<()>>
    where
        Self: 'a,
    {
        Box::pin((*self).0.rollback())
    }
}

/// Default SQL-command-based [`TypedTransaction`] wrapper (`BEGIN` / `COMMIT` / `ROLLBACK`) for
/// [`TypedConnection`] drivers without a driver-native transaction handle.
///
/// Dropping a [`TypedSqlTransaction`] without calling [`commit`](TypedTransaction::commit) or
/// [`rollback`](TypedTransaction::rollback) synchronously marks the underlying connection dirty
/// via [`TypedConnection::mark_dirty`] so pools roll back or evict it on return.
#[derive(Debug)]
pub struct TypedSqlTransaction<'c, C: TypedConnection + ?Sized> {
    connection: &'c mut C,
    finished: bool,
}

impl<'c, C: TypedConnection + ?Sized> TypedSqlTransaction<'c, C> {
    /// Starts a transaction by executing `BEGIN` on `connection`.
    ///
    /// # Errors
    /// Returns an error if executing `BEGIN` fails.
    pub async fn begin(connection: &'c mut C) -> Result<Self> {
        let _ = connection.execute_refs("BEGIN", &[]).await?;
        Ok(Self {
            connection,
            finished: false,
        })
    }
}

impl<C: TypedConnection + ?Sized> Drop for TypedSqlTransaction<'_, C> {
    fn drop(&mut self) {
        if !self.finished {
            self.connection.mark_dirty();
        }
    }
}

impl<C: TypedConnection + ?Sized> TypedTransaction for TypedSqlTransaction<'_, C> {
    type QueryResult<'t>
        = C::QueryResult<'t>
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

    fn prepare<'t, 'p>(&'t mut self, sql: &'p str) -> impl Future<Output = Result<Statement>> + Send
    where
        't: 'p,
    {
        self.connection.prepare(sql)
    }

    fn execute_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<u64>> + Send
    where
        't: 'p,
    {
        self.connection.execute_prepared_refs(stmt, params)
    }

    fn query_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<Self::QueryResult<'t>>> + Send
    where
        't: 'p,
    {
        self.connection.query_prepared_refs(stmt, params)
    }

    async fn commit(mut self) -> Result<()> {
        self.finished = true;
        if let Err(err) = self.connection.execute_refs("COMMIT", &[]).await {
            self.connection.mark_dirty();
            return Err(err);
        }
        Ok(())
    }

    async fn rollback(mut self) -> Result<()> {
        self.finished = true;
        if let Err(err) = self.connection.execute_refs("ROLLBACK", &[]).await {
            self.connection.mark_dirty();
            return Err(err);
        }
        Ok(())
    }
}

/// Default SQL-command-based transaction wrapper (`BEGIN` / `COMMIT` / `ROLLBACK`) for drivers
/// that execute transaction control via SQL statements on `&mut dyn Connection`.
///
/// Dropping a [`SqlTransaction`] without calling [`SqlTransaction::commit`] or
/// [`SqlTransaction::rollback`] synchronously calls [`Connection::mark_dirty`] on the underlying
/// connection so pools roll back or evict it on return.
#[derive(Debug)]
pub struct SqlTransaction<'c, C: Connection + ?Sized> {
    connection: &'c mut C,
    finished: bool,
}

impl<'c, C: Connection + ?Sized> SqlTransaction<'c, C> {
    /// Starts a transaction by executing `BEGIN` on `connection`.
    ///
    /// # Errors
    /// Returns an error if executing `BEGIN` fails.
    pub async fn begin(connection: &'c mut C) -> Result<Self> {
        let _ = connection.execute_refs("BEGIN", &[]).await?;
        Ok(Self {
            connection,
            finished: false,
        })
    }

    /// Executes a SQL statement with zero-copy [`Params`] inside the transaction.
    ///
    /// # Errors
    /// Returns an error if execution fails.
    pub async fn execute<P: Params + Send>(&mut self, sql: &str, params: P) -> Result<u64> {
        let refs = params.as_value_refs();
        self.connection.execute_refs(sql, refs.as_ref()).await
    }

    /// Executes a SQL query with zero-copy [`Params`] inside the transaction.
    ///
    /// # Errors
    /// Returns an error if the query fails.
    pub async fn query<'a, P: Params + Send>(
        &'a mut self,
        sql: &str,
        params: P,
    ) -> Result<BoxQueryResult<'a>> {
        let refs = params.as_value_refs();
        self.connection.query_refs(sql, refs.as_ref()).await
    }

    /// Commits the transaction.
    ///
    /// # Errors
    /// Returns an error if executing `COMMIT` fails.
    #[expect(
        clippy::same_name_method,
        reason = "inherent non-boxed commit avoids boxing when holding SqlTransaction directly"
    )]
    pub async fn commit(mut self) -> Result<()> {
        self.finished = true;
        if let Err(err) = self.connection.execute_refs("COMMIT", &[]).await {
            self.connection.mark_dirty();
            return Err(err);
        }
        Ok(())
    }

    /// Rolls back the transaction.
    ///
    /// # Errors
    /// Returns an error if executing `ROLLBACK` fails.
    #[expect(
        clippy::same_name_method,
        reason = "inherent non-boxed rollback avoids boxing when holding SqlTransaction directly"
    )]
    pub async fn rollback(mut self) -> Result<()> {
        self.finished = true;
        if let Err(err) = self.connection.execute_refs("ROLLBACK", &[]).await {
            self.connection.mark_dirty();
            return Err(err);
        }
        Ok(())
    }
}

impl<C: Connection + ?Sized> Drop for SqlTransaction<'_, C> {
    fn drop(&mut self) {
        if !self.finished {
            self.connection.mark_dirty();
        }
    }
}

impl<C: Connection + ?Sized> Transaction for SqlTransaction<'_, C> {
    fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        self.connection.execute_refs(sql, params)
    }

    fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p,
    {
        self.connection.query_refs(sql, params)
    }

    fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<Statement>>
    where
        'c: 'p,
    {
        self.connection.prepare(sql)
    }

    fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        self.connection.execute_prepared_refs(stmt, params)
    }

    fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p,
    {
        self.connection.query_prepared_refs(stmt, params)
    }

    fn commit<'a>(self: Box<Self>) -> BoxFuture<'a, Result<()>>
    where
        Self: 'a,
    {
        Box::pin((*self).commit())
    }

    fn rollback<'a>(self: Box<Self>) -> BoxFuture<'a, Result<()>>
    where
        Self: 'a,
    {
        Box::pin((*self).rollback())
    }
}

/// Zero-boxing concrete connection trait for static/generic high-performance service consumers.
///
/// Drivers implementing [`TypedConnection`] automatically get dyn-erased [`Connection`] support
/// via [`DynConnection`].
pub trait TypedConnection: Debug + Send {
    /// Concrete streaming query result type borrowing this connection.
    type QueryResult<'c>: TypedQueryResult + Unpin + 'c
    where
        Self: 'c;

    /// Returns the connection URL.
    fn url(&self) -> &str;

    /// Executes a SQL statement with zero-copy borrowed [`ValueRef`] parameters.
    fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<u64>> + Send
    where
        'c: 'p;

    /// Executes a SQL query and returns a streaming [`QueryResult`](crate::QueryResult) borrowing
    /// this connection.
    fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
    where
        'c: 'p;

    /// Prepares a SQL statement and returns an unbound [`Statement`] handle.
    fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> impl Future<Output = Result<Statement>> + Send
    where
        'c: 'p,
    {
        async move { Ok(Statement::new(sql, ResultSchema::empty())) }
    }

    /// Executes a previously prepared [`Statement`].
    fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<u64>> + Send
    where
        'c: 'p,
    {
        async move { self.execute_refs(stmt.sql(), params).await }
    }

    /// Queries a previously prepared [`Statement`].
    fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
    where
        'c: 'p,
    {
        async move { self.query_refs(stmt.sql(), params).await }
    }

    /// Executes a multi-statement SQL batch (e.g. migrations or bulk DDL/DML scripts).
    fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> impl Future<Output = Result<u64>> + Send
    where
        'c: 'p,
    {
        async move { self.execute_refs(sql, &[]).await }
    }

    /// Starts a driver-native transaction on this connection.
    ///
    /// Concrete OLTP drivers also expose a zero-boxing `begin_transaction(&mut self)` method
    /// returning their concrete [`TypedTransaction`] type directly.
    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        Box::pin(async move {
            let tx = TypedSqlTransaction::begin(self).await?;
            Ok(Box::new(DynTransaction::new(tx)) as Box<dyn Transaction + 'c>)
        })
    }

    /// Returns `true` if this connection has uncommitted/aborted transaction state or an
    /// unrecovered transport error and requires [`Self::reset`] (or eviction) before pool reuse.
    fn is_dirty(&self) -> bool {
        false
    }

    /// Synchronously marks this connection as dirty (e.g., when a transaction is dropped without
    /// commit/rollback or a query is cancelled mid-flight).
    fn mark_dirty(&mut self) {}

    /// Attempts to clean up a dirty connection (rolling back any pending transaction and verifying
    /// usability) before returning it to a [`Pool`](crate::Pool).
    ///
    /// Returning `Err(_)` causes [`PooledConnection`](crate::PooledConnection) to close and evict
    /// the connection instead of reusing it.
    fn reset(&mut self) -> impl Future<Output = Result<()>> + Send {
        let dirty = self.is_dirty();
        async move {
            if dirty {
                Err(Error::connection("dirty connection does not support reset"))
            } else {
                Ok(())
            }
        }
    }

    /// Closes the connection and releases resources.
    fn close(&mut self) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }

    /// Lightweight health probe used by [`Pool`](crate::Pool) before/after checkout.
    fn is_healthy(&mut self) -> impl Future<Output = bool> + Send {
        async { true }
    }

    /// Retrieves schema and table [`Metadata`] wrapped in `Arc`.
    fn metadata(&mut self) -> impl Future<Output = Result<Arc<Metadata>>> + Send {
        async move {
            #[cfg(feature = "sql-parse")]
            let metadata = Metadata::with_dialect(self.dialect());
            #[cfg(not(feature = "sql-parse"))]
            let metadata = Metadata::new();
            Ok(Arc::new(metadata))
        }
    }

    /// Returns the SQL [`Dialect`] used by this connection.
    #[cfg(feature = "sql-parse")]
    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(GenericDialect)
    }

    /// Classifies a parsed SQL statement, allowing drivers to customize statement detection.
    #[cfg(feature = "sql-parse")]
    fn match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        default_match_statement(statement)
    }

    /// Parses a SQL string and classifies it as [`StatementMetadata`].
    #[cfg(feature = "sql-parse")]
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

    /// Returns `true` if every statement in `sql` is permitted in read-only mode.
    #[cfg(feature = "sql-parse")]
    fn is_read_only_sql(&self, sql: &str) -> bool {
        is_read_only_sql(self.dialect().as_ref(), sql)
    }
}

/// Dyn-compatible connection to a data source.
///
/// Single-session `&mut self` connection supporting streaming [`BoxQueryResult`], zero-copy
/// [`ValueRef`] parameters, unbound [`Statement`] handles, batch execution, and shared
/// `Arc<Metadata>`.
pub trait Connection: Debug + Send {
    /// Returns the connection URL.
    fn url(&self) -> &str;

    /// Executes a SQL statement with zero-copy borrowed [`ValueRef`] parameters.
    fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p;

    /// Executes a SQL query with zero-copy borrowed [`ValueRef`] parameters and returns a
    /// streaming [`BoxQueryResult`] borrowing this connection.
    fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p;

    /// Prepares a SQL statement and returns an unbound [`Statement`] handle.
    fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<Statement>>
    where
        'c: 'p,
    {
        let sql_owned: Arc<str> = Arc::from(sql);
        Box::pin(async move { Ok(Statement::new(sql_owned, ResultSchema::empty())) })
    }

    /// Executes a previously prepared [`Statement`] with borrowed parameters.
    fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        self.execute_refs(stmt.sql(), params)
    }

    /// Queries a previously prepared [`Statement`] with borrowed parameters.
    fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p,
    {
        self.query_refs(stmt.sql(), params)
    }

    /// Executes a multi-statement SQL batch.
    fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        self.execute_refs(sql, &[])
    }

    /// Starts a driver-native transaction on this connection.
    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        Box::pin(async move {
            let tx = SqlTransaction::begin(self).await?;
            Ok(Box::new(tx) as Box<dyn Transaction + 'c>)
        })
    }

    /// Returns `true` if this connection has uncommitted/aborted transaction state or an
    /// unrecovered transport error and requires [`Self::reset`] (or eviction) before pool reuse.
    fn is_dirty(&self) -> bool {
        false
    }

    /// Synchronously marks this connection as dirty (e.g., when a transaction is dropped without
    /// commit/rollback or a query is cancelled mid-flight).
    fn mark_dirty(&mut self) {}

    /// Attempts to clean up a dirty connection (rolling back any pending transaction and verifying
    /// usability) before returning it to a [`DynPool`](crate::DynPool).
    ///
    /// Returning `Err(_)` causes [`PooledConnection`](crate::PooledConnection) to close and evict
    /// the connection instead of reusing it.
    fn reset(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if self.is_dirty() {
                Err(Error::connection("dirty connection does not support reset"))
            } else {
                Ok(())
            }
        })
    }

    /// Closes the connection and releases any associated resources.
    fn close(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Lightweight health probe used by connection pools.
    fn is_healthy(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(async { true })
    }

    /// Retrieves schema and table [`Metadata`] wrapped in `Arc`.
    fn metadata(&mut self) -> BoxFuture<'_, Result<Arc<Metadata>>> {
        #[cfg(feature = "sql-parse")]
        let metadata = Metadata::with_dialect(self.dialect());
        #[cfg(not(feature = "sql-parse"))]
        let metadata = Metadata::new();
        Box::pin(async move { Ok(Arc::new(metadata)) })
    }

    /// Returns the SQL [`Dialect`] used by this connection.
    #[cfg(feature = "sql-parse")]
    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(GenericDialect)
    }

    /// Parses a SQL string and classifies it as [`StatementMetadata`].
    #[cfg(feature = "sql-parse")]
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

    /// Classifies a parsed SQL statement using the default mapping.
    #[cfg(feature = "sql-parse")]
    fn default_match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        default_match_statement(statement)
    }

    /// Classifies a parsed SQL statement, allowing drivers to customize statement detection.
    #[cfg(feature = "sql-parse")]
    fn match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        self.default_match_statement(statement)
    }

    /// Returns `true` if every statement in `sql` is permitted in read-only mode.
    #[cfg(feature = "sql-parse")]
    fn is_read_only_sql(&self, sql: &str) -> bool {
        is_read_only_sql(self.dialect().as_ref(), sql)
    }
}

/// Blanket adapter exposing any concrete [`TypedConnection`] as a dyn [`Connection`].
#[derive(Debug)]
pub struct DynConnection<C>(pub C);

impl<C> DynConnection<C> {
    /// Wraps a concrete [`TypedConnection`].
    #[must_use]
    pub const fn new(inner: C) -> Self {
        Self(inner)
    }

    /// Unwraps and returns the inner concrete connection.
    #[must_use]
    pub fn into_inner(self) -> C {
        self.0
    }
}

impl<C: TypedConnection + 'static> Connection for DynConnection<C> {
    fn url(&self) -> &str {
        self.0.url()
    }

    fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        Box::pin(self.0.execute_refs(sql, params))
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
            let res = self.0.query_refs(sql, params).await?;
            let boxed: BoxQueryResult<'c> = Box::pin(res);
            Ok(boxed)
        })
    }

    fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<Statement>>
    where
        'c: 'p,
    {
        Box::pin(self.0.prepare(sql))
    }

    fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        Box::pin(self.0.execute_prepared_refs(stmt, params))
    }

    fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p,
    {
        Box::pin(async move {
            let res = self.0.query_prepared_refs(stmt, params).await?;
            let boxed: BoxQueryResult<'c> = Box::pin(res);
            Ok(boxed)
        })
    }

    fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        Box::pin(self.0.execute_batch(sql))
    }

    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        self.0.begin()
    }

    fn is_dirty(&self) -> bool {
        self.0.is_dirty()
    }

    fn mark_dirty(&mut self) {
        self.0.mark_dirty();
    }

    fn reset(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.0.reset())
    }

    fn close(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.0.close())
    }

    fn is_healthy(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(self.0.is_healthy())
    }

    fn metadata(&mut self) -> BoxFuture<'_, Result<Arc<Metadata>>> {
        Box::pin(self.0.metadata())
    }

    #[cfg(feature = "sql-parse")]
    fn dialect(&self) -> Box<dyn Dialect> {
        self.0.dialect()
    }

    #[cfg(feature = "sql-parse")]
    fn parse_sql(&self, sql: &str) -> StatementMetadata {
        self.0.parse_sql(sql)
    }

    #[cfg(feature = "sql-parse")]
    fn match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        self.0.match_statement(statement)
    }

    #[cfg(feature = "sql-parse")]
    fn is_read_only_sql(&self, sql: &str) -> bool {
        self.0.is_read_only_sql(sql)
    }
}

/// Borrowing adapter exposing `&mut C` (where `C: TypedConnection`) as `&mut dyn Connection`
/// with zero allocation (useful for shared metadata helpers).
#[derive(Debug)]
pub struct DynConnectionRef<'a, C: ?Sized>(pub &'a mut C);

impl<C: TypedConnection + ?Sized> Connection for DynConnectionRef<'_, C> {
    fn url(&self) -> &str {
        self.0.url()
    }

    fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        Box::pin(self.0.execute_refs(sql, params))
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
            let res = self.0.query_refs(sql, params).await?;
            let boxed: BoxQueryResult<'c> = Box::pin(res);
            Ok(boxed)
        })
    }

    fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<Statement>>
    where
        'c: 'p,
    {
        Box::pin(self.0.prepare(sql))
    }

    fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        Box::pin(self.0.execute_prepared_refs(stmt, params))
    }

    fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p,
    {
        Box::pin(async move {
            let res = self.0.query_prepared_refs(stmt, params).await?;
            let boxed: BoxQueryResult<'c> = Box::pin(res);
            Ok(boxed)
        })
    }

    fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        Box::pin(self.0.execute_batch(sql))
    }

    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        self.0.begin()
    }

    fn is_dirty(&self) -> bool {
        self.0.is_dirty()
    }

    fn mark_dirty(&mut self) {
        self.0.mark_dirty();
    }

    fn reset(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.0.reset())
    }

    fn close(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.0.close())
    }

    fn is_healthy(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(self.0.is_healthy())
    }

    fn metadata(&mut self) -> BoxFuture<'_, Result<Arc<Metadata>>> {
        Box::pin(self.0.metadata())
    }

    #[cfg(feature = "sql-parse")]
    fn dialect(&self) -> Box<dyn Dialect> {
        self.0.dialect()
    }

    #[cfg(feature = "sql-parse")]
    fn parse_sql(&self, sql: &str) -> StatementMetadata {
        self.0.parse_sql(sql)
    }

    #[cfg(feature = "sql-parse")]
    fn match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        self.0.match_statement(statement)
    }

    #[cfg(feature = "sql-parse")]
    fn is_read_only_sql(&self, sql: &str) -> bool {
        self.0.is_read_only_sql(sql)
    }
}

/// Ergonomic extension methods on [`Connection`] (and `dyn Connection`) accepting zero-copy
/// [`Params`] (`()`, tuples, arrays, `&[ValueRef]`, `&[&dyn ToSql]`), typed `FromRow` queries,
/// and RAII transactions.
pub trait ConnectionExt: Connection {
    /// Executes a SQL statement with zero-copy [`Params`].
    fn execute<'c, 'p, P>(
        &'c mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<u64>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.execute_refs(sql, refs.as_ref()).await
        }
    }

    /// Executes a SQL query with zero-copy [`Params`] and returns a streaming result cursor.
    fn query<'c, 'p, P>(
        &'c mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<BoxQueryResult<'c>>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.query_refs(sql, refs.as_ref()).await
        }
    }

    /// Executes a previously prepared [`Statement`] with zero-copy [`Params`].
    fn execute_prepared<'c, 'p, P>(
        &'c mut self,
        stmt: &'p Statement,
        params: P,
    ) -> impl Future<Output = Result<u64>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.execute_prepared_refs(stmt, refs.as_ref()).await
        }
    }

    /// Queries a previously prepared [`Statement`] with zero-copy [`Params`].
    fn query_prepared<'c, 'p, P>(
        &'c mut self,
        stmt: &'p Statement,
        params: P,
    ) -> impl Future<Output = Result<BoxQueryResult<'c>>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.query_prepared_refs(stmt, refs.as_ref()).await
        }
    }

    /// Executes a query and decodes all returned rows into `Vec<T>` via [`FromRow`].
    fn query_as<'c, 'p, T, P>(
        &'c mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<Vec<T>>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut result = self.query(sql, params).await?;
            result.fetch_all_as::<T>().await
        }
    }

    /// Executes a query and decodes the first row into `T`.
    fn query_one_as<'c, 'p, T, P>(
        &'c mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<T>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut result = self.query(sql, params).await?;
            result.fetch_one_as::<T>().await
        }
    }

    /// Executes a query and decodes the first row into `Option<T>`.
    fn query_optional_as<'c, 'p, T, P>(
        &'c mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<Option<T>>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut result = self.query(sql, params).await?;
            result.fetch_optional_as::<T>().await
        }
    }

    /// Executes a query with a cooperative timeout (returns [`ErrorKind::Cancelled`](crate::ErrorKind::Cancelled) on timeout).
    #[cfg(not(target_family = "wasm"))]
    fn query_with_timeout<'c, 'p, P>(
        &'c mut self,
        sql: &'p str,
        params: P,
        timeout: std::time::Duration,
    ) -> impl Future<Output = Result<BoxQueryResult<'c>>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
    {
        async move {
            tokio::time::timeout(timeout, self.query(sql, params))
                .await
                .map_err(|_elapsed| {
                    Error::cancelled(format!("query timed out after {timeout:?}"))
                })?
        }
    }
}

impl<C: Connection + ?Sized> ConnectionExt for C {}

/// Ergonomic extension methods on concrete [`TypedConnection`]s (zero dyn boxing, zero vtables).
pub trait TypedConnectionExt: TypedConnection {
    /// Executes a SQL statement with zero-copy [`Params`] (zero boxing, zero payload cloning).
    fn execute<'c, 'p, P>(
        &'c mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<u64>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.execute_refs(sql, refs.as_ref()).await
        }
    }

    /// Executes a SQL query with zero-copy [`Params`] (zero boxing, zero payload cloning).
    fn query<'c, 'p, P>(
        &'c mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.query_refs(sql, refs.as_ref()).await
        }
    }

    /// Executes a prepared [`Statement`] with zero-copy [`Params`].
    fn execute_prepared<'c, 'p, P>(
        &'c mut self,
        stmt: &'p Statement,
        params: P,
    ) -> impl Future<Output = Result<u64>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.execute_prepared_refs(stmt, refs.as_ref()).await
        }
    }

    /// Queries a prepared [`Statement`] with zero-copy [`Params`].
    fn query_prepared<'c, 'p, P>(
        &'c mut self,
        stmt: &'p Statement,
        params: P,
    ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
    {
        async move {
            let refs = params.as_value_refs();
            self.query_prepared_refs(stmt, refs.as_ref()).await
        }
    }

    /// Executes a query and decodes all returned rows into `Vec<T>` via [`FromRow`].
    fn query_as<'c, 'p, T, P>(
        &'c mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<Vec<T>>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut result = self.query(sql, params).await?;
            result.fetch_all_as::<T>().await
        }
    }

    /// Executes a query and decodes the first row into `T`.
    fn query_one_as<'c, 'p, T, P>(
        &'c mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<T>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut result = self.query(sql, params).await?;
            result.fetch_one_as::<T>().await
        }
    }

    /// Executes a query and decodes the first row into `Option<T>`.
    fn query_optional_as<'c, 'p, T, P>(
        &'c mut self,
        sql: &'p str,
        params: P,
    ) -> impl Future<Output = Result<Option<T>>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
        T: for<'a> FromRow<'a> + Send,
    {
        async move {
            let mut result = self.query(sql, params).await?;
            result.fetch_optional_as::<T>().await
        }
    }

    /// Executes a query with a cooperative timeout (returns
    /// [`ErrorKind::Cancelled`](crate::ErrorKind::Cancelled) on timeout).
    #[cfg(not(target_family = "wasm"))]
    fn query_with_timeout<'c, 'p, P>(
        &'c mut self,
        sql: &'p str,
        params: P,
        timeout: std::time::Duration,
    ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
    where
        'c: 'p,
        P: Params + Send + 'p,
    {
        async move {
            tokio::time::timeout(timeout, self.query(sql, params))
                .await
                .map_err(|_elapsed| {
                    Error::cancelled(format!("query timed out after {timeout:?}"))
                })?
        }
    }
}

impl<C: TypedConnection + ?Sized> TypedConnectionExt for C {}

/// Wrapper [`Connection`] that keeps a resource guard (such as a `tempfile::TempDir`) alive for
/// the full lifetime of the inner connection.
///
/// Used by compression (`gzip`, `zstd`, ...) and transport (`s3`, `http`/`https`) wrappers so
/// lazy file scanners can read downloaded/decompressed temp files across multiple queries.
#[derive(Debug)]
pub struct ScopedConnection<G: Debug + Send> {
    inner: Box<dyn Connection>,
    _guard: G,
}

impl<G: Debug + Send> ScopedConnection<G> {
    /// Wraps `inner` together with a drop guard `guard`.
    #[must_use]
    pub fn new(inner: Box<dyn Connection>, guard: G) -> Self {
        Self {
            inner,
            _guard: guard,
        }
    }
}

impl<G: Debug + Send> Connection for ScopedConnection<G> {
    fn url(&self) -> &str {
        self.inner.url()
    }

    fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        self.inner.execute_refs(sql, params)
    }

    fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p,
    {
        self.inner.query_refs(sql, params)
    }

    fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<Statement>>
    where
        'c: 'p,
    {
        self.inner.prepare(sql)
    }

    fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        self.inner.execute_prepared_refs(stmt, params)
    }

    fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p,
    {
        self.inner.query_prepared_refs(stmt, params)
    }

    fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        self.inner.execute_batch(sql)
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

    fn reset(&mut self) -> BoxFuture<'_, Result<()>> {
        self.inner.reset()
    }

    fn close(&mut self) -> BoxFuture<'_, Result<()>> {
        self.inner.close()
    }

    fn is_healthy(&mut self) -> BoxFuture<'_, bool> {
        self.inner.is_healthy()
    }

    fn metadata(&mut self) -> BoxFuture<'_, Result<Arc<Metadata>>> {
        self.inner.metadata()
    }

    #[cfg(feature = "sql-parse")]
    fn dialect(&self) -> Box<dyn Dialect> {
        self.inner.dialect()
    }

    #[cfg(feature = "sql-parse")]
    fn parse_sql(&self, sql: &str) -> StatementMetadata {
        self.inner.parse_sql(sql)
    }

    #[cfg(feature = "sql-parse")]
    fn match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        self.inner.match_statement(statement)
    }

    #[cfg(feature = "sql-parse")]
    fn is_read_only_sql(&self, sql: &str) -> bool {
        self.inner.is_read_only_sql(sql)
    }
}

/// Opt-in [`Connection`] wrapper (intended for CLI/REPL) that caches `Arc<Metadata>` with a
/// configurable TTL (default 1 minute).
///
/// Unlike v0.21:
/// - Never forces `sqlparser` parsing on `execute()` when the metadata cache is empty.
/// - Shares `Arc<Metadata>` in O(1) instead of deep-cloning the entire metadata tree.
#[derive(Debug)]
pub struct CachedMetadataConnection {
    connection: Box<dyn Connection>,
    locale: String,
    metadata: Option<Arc<Metadata>>,
    timestamp: DateTime,
    ttl: Span,
}

impl CachedMetadataConnection {
    /// Creates a new [`CachedMetadataConnection`] wrapping `connection` with a 1-minute TTL.
    #[must_use]
    pub fn new(connection: Box<dyn Connection>) -> Self {
        let now = Offset::UTC.to_datetime(Timestamp::now());
        Self {
            connection,
            locale: "en".to_string(),
            metadata: None,
            timestamp: now,
            ttl: 1.minute(),
        }
    }

    /// Sets the locale used for primary/foreign key inference.
    pub fn set_locale<S: Into<String>>(&mut self, locale: S) {
        self.locale = locale.into();
    }

    /// Manually invalidates any cached metadata.
    pub fn invalidate(&mut self) {
        self.metadata = None;
    }
}

impl Connection for CachedMetadataConnection {
    fn url(&self) -> &str {
        self.connection.url()
    }

    fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        // Only pay SQL parsing cost when there is actually cached metadata to invalidate.
        #[cfg(feature = "sql-parse")]
        if self.metadata.is_some() && matches!(self.parse_sql(sql), StatementMetadata::DDL) {
            self.metadata = None;
        }
        self.connection.execute_refs(sql, params)
    }

    fn metadata(&mut self) -> BoxFuture<'_, Result<Arc<Metadata>>> {
        Box::pin(async move {
            let now = Offset::UTC.to_datetime(Timestamp::now());
            let expires_at = self.timestamp.checked_add(self.ttl)?;
            if expires_at < now {
                self.metadata = None;
            }

            if let Some(metadata) = &self.metadata {
                return Ok(Arc::clone(metadata));
            }

            let metadata = self.connection.metadata().await?;

            #[cfg(feature = "metadata-inference")]
            let metadata = {
                let mut owned = (*metadata).clone();
                let profile = match language_profile(&self.locale) {
                    Ok(profile) => profile,
                    Err(_) => language_profile("en")?,
                };
                owned.infer_primary_keys(profile);
                owned.infer_foreign_keys(profile);
                Arc::new(owned)
            };

            self.metadata = Some(Arc::clone(&metadata));
            self.timestamp = now;
            Ok(metadata)
        })
    }

    fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p,
    {
        self.connection.query_refs(sql, params)
    }

    fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<Statement>>
    where
        'c: 'p,
    {
        self.connection.prepare(sql)
    }

    fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        #[cfg(feature = "sql-parse")]
        if self.metadata.is_some() && matches!(self.parse_sql(stmt.sql()), StatementMetadata::DDL) {
            self.metadata = None;
        }
        self.connection.execute_prepared_refs(stmt, params)
    }

    fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p,
    {
        self.connection.query_prepared_refs(stmt, params)
    }

    fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        self.metadata = None;
        self.connection.execute_batch(sql)
    }

    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        self.metadata = None;
        self.connection.begin()
    }

    fn is_dirty(&self) -> bool {
        self.connection.is_dirty()
    }

    fn mark_dirty(&mut self) {
        self.connection.mark_dirty();
    }

    fn reset(&mut self) -> BoxFuture<'_, Result<()>> {
        self.connection.reset()
    }

    fn close(&mut self) -> BoxFuture<'_, Result<()>> {
        self.connection.close()
    }

    fn is_healthy(&mut self) -> BoxFuture<'_, bool> {
        self.connection.is_healthy()
    }

    #[cfg(feature = "sql-parse")]
    fn dialect(&self) -> Box<dyn Dialect> {
        self.connection.dialect()
    }

    #[cfg(feature = "sql-parse")]
    fn parse_sql(&self, sql: &str) -> StatementMetadata {
        self.connection.parse_sql(sql)
    }

    #[cfg(feature = "sql-parse")]
    fn match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        self.connection.match_statement(statement)
    }

    #[cfg(feature = "sql-parse")]
    fn is_read_only_sql(&self, sql: &str) -> bool {
        self.connection.is_read_only_sql(sql)
    }
}

type MockExecuteFn = Box<dyn FnMut(&str, &[Value]) -> Result<u64> + Send + Sync>;
type MockQueryFn = Box<dyn FnMut(&str, &[Value]) -> Result<BoxQueryResult<'static>> + Send + Sync>;
type MockParseSqlFn = Box<dyn FnMut(&str) -> StatementMetadata + Send + Sync>;

/// A mock implementation of [`Connection`] for testing.
pub struct MockConnection {
    url: String,
    execute_fn: Option<MockExecuteFn>,
    execute_sql: Option<String>,
    query_fn: Option<MockQueryFn>,
    close_fn: Option<Box<dyn FnMut() -> Result<()> + Send + Sync>>,
    reset_fn: Option<Box<dyn FnMut() -> Result<()> + Send + Sync>>,
    metadata_fn: Option<Box<dyn FnMut() -> Result<Metadata> + Send + Sync>>,
    parse_sql_fn: std::sync::Mutex<Option<MockParseSqlFn>>,
    dirty: bool,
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
        F: FnMut(&str, &[Value]) -> Result<BoxQueryResult<'static>> + Send + Sync + 'static,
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

/// Builder for setting a reset expectation on [`MockConnection`].
#[derive(Debug)]
pub struct MockResetExpectation<'a> {
    mock: &'a mut MockConnection,
}

impl MockResetExpectation<'_> {
    /// Set the closure to call when [`Connection::reset`] is invoked.
    pub fn returning<F>(self, f: F)
    where
        F: FnMut() -> Result<()> + Send + Sync + 'static,
    {
        self.mock.reset_fn = Some(Box::new(f));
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
            reset_fn: None,
            metadata_fn: None,
            parse_sql_fn: std::sync::Mutex::new(None),
            dirty: false,
        }
    }

    /// Set an expectation for [`Connection::execute_refs`].
    pub const fn expect_execute(&mut self) -> MockExecuteExpectation<'_> {
        MockExecuteExpectation {
            mock: self,
            sql: None,
        }
    }

    /// Set an expectation for [`Connection::query_refs`].
    pub const fn expect_query(&mut self) -> MockQueryExpectation<'_> {
        MockQueryExpectation { mock: self }
    }

    /// Set an expectation for [`Connection::close`].
    pub const fn expect_close(&mut self) -> MockCloseExpectation<'_> {
        MockCloseExpectation { mock: self }
    }

    /// Set an expectation for [`Connection::reset`].
    pub const fn expect_reset(&mut self) -> MockResetExpectation<'_> {
        MockResetExpectation { mock: self }
    }

    /// Set an expectation for [`Connection::metadata`].
    pub const fn expect_metadata(&mut self) -> MockMetadataExpectation<'_> {
        MockMetadataExpectation { mock: self }
    }

    /// Set an expectation for `parse_sql`.
    pub const fn expect_parse_sql(&mut self) -> MockParseSqlExpectation<'_> {
        MockParseSqlExpectation { mock: self }
    }
}

impl Default for MockConnection {
    fn default() -> Self {
        Self::new()
    }
}

impl Connection for MockConnection {
    fn url(&self) -> &str {
        &self.url
    }

    fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<u64>>
    where
        'c: 'p,
    {
        let values: Vec<Value> = params.iter().map(ValueRef::to_owned).collect();
        let res = if let Some(expected_sql) = &self.execute_sql
            && sql != expected_sql
        {
            Err(Error::conversion(format!(
                "MockConnection: expected SQL [{expected_sql}], received [{sql}]"
            )))
        } else if let Some(f) = self.execute_fn.as_mut() {
            f(sql, &values)
        } else {
            Err(Error::conversion(
                "MockConnection: execute called without expectation",
            ))
        };
        Box::pin(async move { res })
    }

    fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
    where
        'c: 'p,
    {
        let values: Vec<Value> = params.iter().map(ValueRef::to_owned).collect();
        let res: Result<BoxQueryResult<'c>> = if let Some(f) = self.query_fn.as_mut() {
            f(sql, &values).map(|qr| qr as BoxQueryResult<'c>)
        } else {
            Err(Error::conversion(
                "MockConnection: query called without expectation",
            ))
        };
        Box::pin(async move { res })
    }

    fn is_dirty(&self) -> bool {
        self.dirty
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    fn reset(&mut self) -> BoxFuture<'_, Result<()>> {
        if let Some(f) = self.reset_fn.as_mut() {
            let res = f();
            if res.is_ok() {
                self.dirty = false;
            }
            return Box::pin(async move { res });
        }
        Box::pin(async move {
            if self.dirty {
                if self.execute_fn.is_some() {
                    let _ = self.execute_refs("ROLLBACK", &[]).await?;
                }
                self.dirty = false;
            }
            Ok(())
        })
    }

    fn close(&mut self) -> BoxFuture<'_, Result<()>> {
        let res = if let Some(f) = self.close_fn.as_mut() {
            f()
        } else {
            Ok(())
        };
        Box::pin(async move { res })
    }

    fn metadata(&mut self) -> BoxFuture<'_, Result<Arc<Metadata>>> {
        let res = if let Some(f) = self.metadata_fn.as_mut() {
            f().map(Arc::new)
        } else {
            #[cfg(feature = "sql-parse")]
            let metadata = Metadata::with_dialect(self.dialect());
            #[cfg(not(feature = "sql-parse"))]
            let metadata = Metadata::new();
            Ok(Arc::new(metadata))
        };
        Box::pin(async move { res })
    }

    #[cfg(feature = "sql-parse")]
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
        } else if sql.len() >= 6
            && sql
                .get(..6)
                .is_some_and(|cmd| cmd.eq_ignore_ascii_case("select"))
        {
            StatementMetadata::Query
        } else {
            StatementMetadata::Unknown
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_placeholders_in_unterminated_literals() {
        for suffix in ["'abc ?", "\"abc ?", "$tag$abc ?", "$$abc ?", "$incomplete"] {
            let sql = format!("SELECT 123.45, ?, {suffix}");
            assert_eq!(
                convert_to_numbered_placeholders(&sql),
                format!("SELECT 123.45, $1, {suffix}")
            );
        }
        assert_eq!(parse_dollar_tag(b"abc", 0), None);
        assert_eq!(scan_dollar_quoted(b"$tag", 0, 5), 4);
    }

    #[test]
    fn test_placeholder_conversion_zero_alloc_when_no_question_mark() {
        let sql = "SELECT id, name FROM users WHERE id = 1";
        assert!(matches!(
            convert_to_numbered_placeholders(sql),
            Cow::Borrowed(_)
        ));
        assert!(matches!(convert_to_at_placeholders(sql), Cow::Borrowed(_)));
    }

    #[test]
    fn test_placeholder_conversion_preserves_literals() {
        let sql = "SELECT '?' FROM t WHERE a = ? AND b = ?";
        assert_eq!(
            convert_to_numbered_placeholders(sql),
            "SELECT '?' FROM t WHERE a = $1 AND b = $2"
        );
        assert_eq!(
            convert_to_at_placeholders(sql),
            "SELECT '?' FROM t WHERE a = @P1 AND b = @P2"
        );
    }

    #[test]
    fn test_placeholder_conversion_only_in_quotes_returns_borrowed() {
        let sql_single = "SELECT '?' FROM t";
        assert!(matches!(
            convert_to_numbered_placeholders(sql_single),
            Cow::Borrowed(_)
        ));
        let sql_double = r#"SELECT "?" FROM "t?""#;
        assert!(matches!(
            convert_to_numbered_placeholders(sql_double),
            Cow::Borrowed(_)
        ));
        let sql_mixed = r#"SELECT "col?" FROM t WHERE a = ? AND b = '?'"#;
        assert_eq!(
            convert_to_numbered_placeholders(sql_mixed),
            r#"SELECT "col?" FROM t WHERE a = $1 AND b = '?'"#
        );
    }

    #[test]
    fn test_placeholder_conversion_comments_quotes_and_dollar_quotes() {
        // Escaped single quotes, Postgres E'...' backslash escapes, and escaped double quotes.
        assert_eq!(
            convert_to_numbered_placeholders(
                "SELECT 'it''s ? here', E'don\\'t ? care', e'\\\\' FROM \"t\"\"?\" WHERE a = ?"
            ),
            "SELECT 'it''s ? here', E'don\\'t ? care', e'\\\\' FROM \"t\"\"?\" WHERE a = $1"
        );

        // Line comments and nested block comments.
        assert_eq!(
            convert_to_numbered_placeholders(
                "SELECT ? -- ignore ? here\n + /* outer /* inner ? */ still ? */ ?"
            ),
            "SELECT $1 -- ignore ? here\n + /* outer /* inner ? */ still ? */ $2"
        );
        assert_eq!(
            convert_to_at_placeholders("SELECT ? -- ?\n + /* /* ? */ ? */ ?"),
            "SELECT @P1 -- ?\n + /* /* ? */ ? */ @P2"
        );

        // Dollar-quoted strings ($$...$$ and $tag$...$tag$) vs positional $1.
        assert_eq!(
            convert_to_numbered_placeholders(
                "SELECT $$hello ? world$$, $fn$a ? $other$ b ?$fn$, ?"
            ),
            "SELECT $$hello ? world$$, $fn$a ? $other$ b ?$fn$, $1"
        );
        assert!(matches!(
            convert_to_numbered_placeholders("SELECT $$only ? inside$$ -- and ? /* ? */"),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            convert_to_numbered_placeholders("SELECT $1 + ?"),
            "SELECT $1 + $1"
        );
        assert_eq!(
            convert_to_numbered_placeholders("SELECT $unterminated, ?"),
            "SELECT $unterminated, $1"
        );
    }

    #[test]
    fn test_placeholder_conversion_postgres_jsonb_operators() {
        // ?| and ?& operators preserved while operand ? still converts.
        assert!(matches!(
            convert_to_numbered_placeholders("SELECT * FROM t WHERE data ?| array['a', 'b']"),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            convert_to_numbered_placeholders("SELECT * FROM t WHERE data ?| ? AND data ?& ?"),
            "SELECT * FROM t WHERE data ?| $1 AND data ?& $2"
        );

        // ?? unescapes to literal ? operator.
        assert_eq!(
            convert_to_numbered_placeholders("SELECT * FROM t WHERE data ?? 'key' AND id = ?"),
            "SELECT * FROM t WHERE data ? 'key' AND id = $1"
        );
        assert_eq!(
            convert_to_numbered_placeholders("SELECT * FROM t WHERE data ?? ?"),
            "SELECT * FROM t WHERE data ? $1"
        );

        // Unescaped infix ? following value expressions (ident, quoted ident, ), ], ::jsonb, $1).
        assert!(matches!(
            convert_to_numbered_placeholders("SELECT * FROM t WHERE data ? 'key'"),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            convert_to_numbered_placeholders(
                "SELECT * FROM t WHERE t.data ? 'key' AND (t.data -> 'nested') ? 'sub' AND t.data['a'] ? 'b' AND t.data::jsonb ? 'c' AND \"select\" ? 'd' AND t.data /* c */ ? ? AND id = ?"
            ),
            "SELECT * FROM t WHERE t.data ? 'key' AND (t.data -> 'nested') ? 'sub' AND t.data['a'] ? 'b' AND t.data::jsonb ? 'c' AND \"select\" ? 'd' AND t.data /* c */ ? $1 AND id = $2"
        );
        assert_eq!(
            convert_to_numbered_placeholders("SELECT ?::jsonb ? 'key', $1 ? 'other'"),
            "SELECT $1::jsonb ? 'key', $1 ? 'other'"
        );

        // SQL keywords before ? still convert to placeholders.
        assert_eq!(
            convert_to_numbered_placeholders(
                "SELECT CASE WHEN ? THEN ? ELSE ? END FROM t WHERE a BETWEEN ? AND ? AND b LIKE ? ESCAPE ? LIMIT ? OFFSET ?"
            ),
            "SELECT CASE WHEN $1 THEN $2 ELSE $3 END FROM t WHERE a BETWEEN $4 AND $5 AND b LIKE $6 ESCAPE $7 LIMIT $8 OFFSET $9"
        );
        assert_eq!(
            convert_to_numbered_placeholders(
                "SELECT SUBSTRING(? FROM ? FOR ?) FROM t WHERE x SIMILAR TO ? FETCH FIRST ? ROWS ONLY"
            ),
            "SELECT SUBSTRING($1 FROM $2 FOR $3) FROM t WHERE x SIMILAR TO $4 FETCH FIRST $5 ROWS ONLY"
        );
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_is_read_only_sql_allowed() {
        use sqlparser::dialect::{MySqlDialect, PostgreSqlDialect, SQLiteDialect};

        let generic = GenericDialect {};
        let pg = PostgreSqlDialect {};
        let mysql = MySqlDialect {};
        let sqlite = SQLiteDialect {};

        let allowed: [(&dyn Dialect, &str); 24] = [
            (&generic, "SELECT 1"),
            (&generic, "SELECT 1; SELECT 2"),
            (&generic, "SELECT * FROM a JOIN b ON a.id = b.id"),
            (&generic, "SELECT * FROM (SELECT 1) AS sub"),
            (&generic, "SELECT * FROM (a JOIN b ON a.id = b.id)"),
            (&generic, "SELECT 1 UNION SELECT 2"),
            (&generic, "VALUES (1, 2)"),
            (&generic, "SHOW VIEWS"),
            (&generic, "(SELECT 1)"),
            (&generic, "WITH cte AS (SELECT 1) SELECT * FROM cte"),
            (&generic, "EXPLAIN SELECT 1"),
            (&mysql, "EXPLAIN users"),
            (&mysql, "SHOW TABLES"),
            (&mysql, "SHOW COLUMNS FROM t"),
            (&mysql, "SHOW DATABASES"),
            (&mysql, "SHOW CREATE TABLE t"),
            (&mysql, "SHOW VARIABLES"),
            (&mysql, "SHOW STATUS"),
            (&mysql, "SHOW COLLATION"),
            (&pg, "SHOW search_path"),
            (&sqlite, "PRAGMA foreign_keys"),
            (&sqlite, "PRAGMA table_info('users')"),
            (&sqlite, "PRAGMA database_list"),
            (&mysql, "SHOW FUNCTIONS"),
        ];
        for (dialect, sql) in allowed {
            assert!(is_read_only_sql(dialect, sql), "expected allowed: {sql}");
        }
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_is_read_only_sql_blocked() {
        use sqlparser::dialect::{PostgreSqlDialect, SQLiteDialect};

        let generic = GenericDialect {};
        let pg = PostgreSqlDialect {};
        let sqlite = SQLiteDialect {};

        let blocked: [(&dyn Dialect, &str); 20] = [
            (&generic, ""),
            (&generic, "SELECT FROM WHERE ???"),
            (&generic, "INSERT INTO t VALUES (1)"),
            (&generic, "UPDATE t SET a = 1"),
            (&generic, "DELETE FROM t"),
            (&generic, "CREATE TABLE t (a INT)"),
            (&generic, "DROP TABLE t"),
            (&generic, "EXPLAIN DELETE FROM t"),
            (&generic, "SELECT * INTO new_t FROM old_t"),
            (&generic, "SELECT * FROM t FOR UPDATE"),
            (&generic, "SELECT * FROM (SELECT * FROM t FOR UPDATE) sub"),
            (
                &generic,
                "SELECT * FROM (a JOIN (SELECT * FROM b FOR UPDATE) c ON a.id = c.id)",
            ),
            (&pg, "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"),
            (
                &pg,
                "WITH d AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM d",
            ),
            (&sqlite, "PRAGMA foreign_keys = ON"),
            (&sqlite, "PRAGMA journal_mode(wal)"),
            (&sqlite, "ATTACH DATABASE 'x.db' AS x"),
            (&pg, "COPY t TO '/tmp/x'"),
            (&generic, "SELECT 1; DROP TABLE t"),
            (&generic, "SELECT 1 UNION (SELECT * FROM t FOR UPDATE)"),
        ];
        for (dialect, sql) in blocked {
            assert!(!is_read_only_sql(dialect, sql), "expected blocked: {sql}");
        }
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_default_match_statement_all_categories() {
        let dialect = GenericDialect {};
        let ddl_cases = [
            "CREATE SCHEMA s",
            "CREATE DATABASE d",
            "CREATE VIEW v AS SELECT 1",
            "CREATE INDEX i ON t (a)",
            "CREATE TABLE t (a INT)",
            "CREATE SEQUENCE seq",
            "ALTER TABLE t ADD COLUMN b INT",
            "DROP TABLE t",
        ];
        for sql in ddl_cases {
            let stmts = Parser::parse_sql(&dialect, sql).expect("parse ddl");
            assert_eq!(default_match_statement(&stmts[0]), StatementMetadata::DDL);
        }

        let write_cases = [
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1",
            "DELETE FROM t",
        ];
        for sql in write_cases {
            let stmts = Parser::parse_sql(&dialect, sql).expect("parse dml");
            assert_eq!(default_match_statement(&stmts[0]), StatementMetadata::DML);
        }

        let query_stmts = Parser::parse_sql(&dialect, "SELECT 1").expect("parse query");
        assert_eq!(
            default_match_statement(&query_stmts[0]),
            StatementMetadata::Query
        );

        let unknown_stmts = Parser::parse_sql(&dialect, "SHOW TABLES").expect("parse show");
        assert_eq!(
            default_match_statement(&unknown_stmts[0]),
            StatementMetadata::Unknown
        );
    }

    #[derive(Debug)]
    struct DummyTypedConn {
        url: String,
        dirty: bool,
    }

    impl TypedConnection for DummyTypedConn {
        type QueryResult<'c> = crate::result::MemoryQueryResult;

        fn url(&self) -> &str {
            &self.url
        }

        fn is_dirty(&self) -> bool {
            self.dirty
        }

        fn mark_dirty(&mut self) {
            self.dirty = true;
        }

        fn reset(&mut self) -> impl Future<Output = Result<()>> + Send {
            self.dirty = false;
            std::future::ready(Ok(()))
        }

        fn execute_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            params: &'p [ValueRef<'p>],
        ) -> impl Future<Output = Result<u64>> + Send
        where
            'c: 'p,
        {
            let count = params.len() as u64;
            async move { Ok(count) }
        }

        fn query_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [ValueRef<'p>],
        ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
        where
            'c: 'p,
        {
            std::future::ready(Ok(crate::result::MemoryQueryResult::new(
                vec!["id".to_string()],
                vec![vec![Value::I64(42)]],
            )))
        }
    }

    #[derive(Debug)]
    struct MinimalDynConn;

    impl Connection for MinimalDynConn {
        fn url(&self) -> &'static str {
            "minimal://"
        }

        fn execute_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            params: &'p [ValueRef<'p>],
        ) -> BoxFuture<'p, Result<u64>>
        where
            'c: 'p,
        {
            let count = params.len() as u64;
            Box::pin(async move { Ok(count) })
        }

        fn query_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [ValueRef<'p>],
        ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
        where
            'c: 'p,
        {
            Box::pin(async {
                Ok(Box::pin(crate::result::MemoryQueryResult::new(
                    vec!["id".to_string()],
                    vec![vec![Value::I64(7)]],
                )) as BoxQueryResult<'c>)
            })
        }
    }

    #[derive(Debug)]
    struct SlowConn;

    impl Connection for SlowConn {
        fn url(&self) -> &'static str {
            "slow://"
        }

        fn execute_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [ValueRef<'p>],
        ) -> BoxFuture<'p, Result<u64>>
        where
            'c: 'p,
        {
            Box::pin(async { Ok(0) })
        }

        fn query_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [ValueRef<'p>],
        ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
        where
            'c: 'p,
        {
            Box::pin(async {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                Ok(Box::pin(crate::result::MemoryQueryResult::default()) as BoxQueryResult<'c>)
            })
        }
    }

    #[cfg(feature = "sql-parse")]
    fn assert_sql_parse_connection(conn: &dyn Connection) {
        let _ = conn.dialect();
        assert_eq!(conn.parse_sql("SELECT 1"), StatementMetadata::Query);
        let stmts = Parser::parse_sql(&GenericDialect {}, "SELECT 1").expect("parse");
        assert_eq!(conn.match_statement(&stmts[0]), StatementMetadata::Query);
        assert!(conn.is_read_only_sql("SELECT 1"));
    }

    async fn exercise_conn_ref(typed: &mut DummyTypedConn) -> Result<()> {
        let mut conn_ref = DynConnectionRef(typed);
        assert_eq!(conn_ref.url(), "typed://db");
        assert_eq!(conn_ref.execute("X", (1i32,)).await?, 1);
        let s = conn_ref.prepare("SELECT 1").await?;
        assert_eq!(conn_ref.execute_prepared(&s, ()).await?, 0);
        let mut r = conn_ref.query_prepared(&s, ()).await?;
        assert_eq!(r.fetch_one_as::<(i64,)>().await?, (42,));
        drop(r);
        let mut r2 = conn_ref.query("SELECT 1", ()).await?;
        assert_eq!(r2.fetch_one_as::<(i64,)>().await?, (42,));
        drop(r2);
        assert_eq!(conn_ref.execute_batch("X").await?, 0);
        assert!(conn_ref.is_healthy().await);
        let _ = conn_ref.metadata().await?;
        conn_ref.close().await?;
        #[cfg(feature = "sql-parse")]
        assert_sql_parse_connection(&conn_ref);
        Ok(())
    }

    #[tokio::test]
    async fn test_typed_dyn_and_ref_connection_delegation() -> Result<()> {
        let mut typed = DummyTypedConn {
            url: "typed://db".to_string(),
            dirty: false,
        };
        assert_eq!(typed.url(), "typed://db");
        assert_eq!(typed.execute("INSERT ?", (1i32,)).await?, 1);
        let stmt = typed.prepare("SELECT ?").await?;
        assert_eq!(typed.execute_prepared(&stmt, (1i32, 2i32)).await?, 2);
        let mut q = typed.query_prepared(&stmt, ()).await?;
        assert_eq!(q.fetch_one_as::<(i64,)>().await?, (42,));
        drop(q);
        assert_eq!(
            typed.query_as::<(i64,), _>("SELECT 1", ()).await?,
            vec![(42,)]
        );
        assert_eq!(
            typed.query_one_as::<(i64,), _>("SELECT 1", ()).await?,
            (42,)
        );
        assert_eq!(
            typed.query_optional_as::<(i64,), _>("SELECT 1", ()).await?,
            Some((42,))
        );
        assert_eq!(typed.execute_batch("SELECT 1").await?, 0);
        assert!(typed.is_healthy().await);
        let _ = typed.metadata().await?;
        typed.close().await?;

        #[cfg(feature = "sql-parse")]
        let _ = typed.dialect();
        #[cfg(feature = "sql-parse")]
        assert_eq!(typed.parse_sql("SELECT 1"), StatementMetadata::Query);
        #[cfg(feature = "sql-parse")]
        assert_eq!(typed.parse_sql("SELECT ??? bad"), StatementMetadata::Query);
        #[cfg(feature = "sql-parse")]
        assert_eq!(typed.parse_sql("???"), StatementMetadata::Unknown);
        #[cfg(feature = "sql-parse")]
        assert!(typed.is_read_only_sql("SELECT 1"));

        exercise_conn_ref(&mut typed).await?;

        // DynConnection delegation
        let mut dyn_conn = DynConnection::new(typed);
        assert_eq!(dyn_conn.url(), "typed://db");
        assert_eq!(dyn_conn.execute("X", (1i32,)).await?, 1);
        let s = dyn_conn.prepare("SELECT 1").await?;
        assert_eq!(dyn_conn.execute_prepared(&s, ()).await?, 0);
        let mut r = dyn_conn.query_prepared(&s, ()).await?;
        assert_eq!(r.fetch_one_as::<(i64,)>().await?, (42,));
        drop(r);
        assert_eq!(
            dyn_conn.query_one_as::<(i64,), _>("SELECT 1", ()).await?,
            (42,)
        );
        assert_eq!(
            dyn_conn
                .query_optional_as::<(i64,), _>("SELECT 1", ())
                .await?,
            Some((42,))
        );
        assert_eq!(
            dyn_conn.query_as::<(i64,), _>("SELECT 1", ()).await?,
            vec![(42,)]
        );
        assert_eq!(dyn_conn.execute_batch("X").await?, 0);
        assert!(dyn_conn.is_healthy().await);
        let _ = dyn_conn.metadata().await?;
        dyn_conn.close().await?;
        #[cfg(feature = "sql-parse")]
        assert_sql_parse_connection(&dyn_conn);
        let inner = dyn_conn.into_inner();
        assert_eq!(inner.url(), "typed://db");
        Ok(())
    }

    #[tokio::test]
    async fn test_connection_defaults_and_timeout() -> Result<()> {
        let mut conn = MinimalDynConn;
        assert_eq!(conn.url(), "minimal://");
        let stmt = conn.prepare("SELECT 1").await?;
        assert_eq!(conn.execute_prepared(&stmt, (1i32,)).await?, 1);
        let mut res = conn.query_prepared(&stmt, ()).await?;
        assert_eq!(res.fetch_one_as::<(i64,)>().await?, (7,));
        drop(res);
        assert_eq!(conn.execute_batch("SELECT 1").await?, 0);
        assert!(conn.is_healthy().await);
        let _ = conn.metadata().await?;
        conn.close().await?;
        let mut timed = conn
            .query_with_timeout("SELECT 1", (), std::time::Duration::from_secs(1))
            .await?;
        assert_eq!(timed.fetch_one_as::<(i64,)>().await?, (7,));
        drop(timed);

        #[cfg(feature = "sql-parse")]
        assert_sql_parse_connection(&conn);
        #[cfg(feature = "sql-parse")]
        assert_eq!(
            conn.parse_sql("SELECT ??? invalid"),
            StatementMetadata::Query
        );
        #[cfg(feature = "sql-parse")]
        assert_eq!(conn.parse_sql("???"), StatementMetadata::Unknown);

        let mut slow = SlowConn;
        assert_eq!(slow.url(), "slow://");
        assert_eq!(slow.execute("X", ()).await?, 0);
        let mut result = slow
            .query_with_timeout("SELECT 1", (), std::time::Duration::from_secs(2))
            .await?;
        assert!(result.next().await?.is_none());
        drop(result);
        let err = slow
            .query_with_timeout("SELECT 1", (), std::time::Duration::from_millis(5))
            .await
            .expect_err("expected timeout");
        assert!(matches!(err.kind(), crate::ErrorKind::Cancelled(_)));
        Ok(())
    }

    #[tokio::test]
    async fn test_sql_transaction_commit_rollback_and_drop() -> Result<()> {
        let log = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log_exec = Arc::clone(&log);

        let mut mock = MockConnection::new();
        mock.expect_execute().returning(move |sql, _params| {
            log_exec.lock().expect("lock").push(sql.to_string());
            Ok(1)
        });
        mock.expect_query().returning(|_sql, _params| {
            Ok(Box::pin(crate::result::MemoryQueryResult::new(
                vec!["v".to_string()],
                vec![vec![Value::I64(9)]],
            )))
        });

        let mut tx = mock.begin().await?;
        assert_eq!(tx.execute("INSERT INTO t VALUES (?)", (1i32,)).await?, 1);
        let mut q = tx.query("SELECT 9", ()).await?;
        assert_eq!(q.fetch_one_as::<(i64,)>().await?, (9,));
        drop(q);
        tx.commit().await?;

        let tx2 = mock.begin().await?;
        tx2.rollback().await?;

        // Drop without commit/rollback marks the connection dirty so reset/pool rolls it back.
        let tx3 = mock.begin().await?;
        drop(tx3);
        assert!(mock.is_dirty());
        mock.reset().await?;
        assert!(!mock.is_dirty());

        // Savepoint helpers
        let mut tx4 = mock.begin().await?;
        tx4.savepoint("sp_1").await?;
        tx4.rollback_to_savepoint("sp_1").await?;
        tx4.release_savepoint("sp_1").await?;
        assert!(tx4.savepoint("bad; DROP TABLE x").await.is_err());
        assert!(tx4.savepoint("").await.is_err());
        tx4.commit().await?;

        let recorded = log.lock().expect("lock").clone();
        assert_eq!(
            recorded,
            vec![
                "BEGIN",
                "INSERT INTO t VALUES (?)",
                "COMMIT",
                "BEGIN",
                "ROLLBACK",
                "BEGIN",
                "ROLLBACK",
                "BEGIN",
                "SAVEPOINT sp_1",
                "ROLLBACK TO SAVEPOINT sp_1",
                "RELEASE SAVEPOINT sp_1",
                "COMMIT",
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_scoped_connection_drop_and_delegation() -> Result<()> {
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Debug)]
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dropped = Arc::new(AtomicBool::new(false));
        let mut scoped =
            ScopedConnection::new(Box::new(MinimalDynConn), DropFlag(Arc::clone(&dropped)));
        assert_eq!(scoped.url(), "minimal://");
        assert_eq!(scoped.execute("A", (1i32,)).await?, 1);
        let s = scoped.prepare("SELECT 1").await?;
        assert_eq!(scoped.execute_prepared(&s, ()).await?, 0);
        let mut r = scoped.query_prepared(&s, ()).await?;
        assert_eq!(r.fetch_one_as::<(i64,)>().await?, (7,));
        drop(r);
        let mut r2 = scoped.query("SELECT 1", ()).await?;
        assert_eq!(r2.fetch_one_as::<(i64,)>().await?, (7,));
        drop(r2);
        assert_eq!(scoped.execute_batch("A").await?, 0);
        assert!(scoped.is_healthy().await);
        let _ = scoped.metadata().await?;
        scoped.close().await?;
        #[cfg(feature = "sql-parse")]
        assert_sql_parse_connection(&scoped);
        assert!(!dropped.load(Ordering::SeqCst));
        drop(scoped);
        assert!(dropped.load(Ordering::SeqCst));
        Ok(())
    }

    #[tokio::test]
    async fn test_cached_metadata_connection_lifecycle() -> Result<()> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let meta_calls = Arc::new(AtomicUsize::new(0));
        let meta_calls_clone = Arc::clone(&meta_calls);

        let mut mock = MockConnection::new();
        mock.expect_execute().returning(|_, _| Ok(1));
        mock.expect_query().returning(|_, _| {
            Ok(Box::pin(crate::result::MemoryQueryResult::new(
                vec!["c".to_string()],
                vec![vec![Value::I64(1)]],
            )))
        });
        mock.expect_metadata().with().returning(move || {
            meta_calls_clone.fetch_add(1, Ordering::SeqCst);
            Ok(Metadata::new())
        });

        let mut cached = CachedMetadataConnection::new(Box::new(mock));
        cached.set_locale("invalid_locale_fallback");
        assert_eq!(cached.url(), "");

        // Execute before cache is populated (no-op invalidation)
        assert_eq!(cached.execute("CREATE TABLE t (id INT)", ()).await?, 1);

        // Miss -> fetches metadata (1)
        let _ = cached.metadata().await?;
        assert_eq!(meta_calls.load(Ordering::SeqCst), 1);

        // Hit -> cached (still 1)
        let _ = cached.metadata().await?;
        assert_eq!(meta_calls.load(Ordering::SeqCst), 1);

        // DML does NOT invalidate cache
        assert_eq!(cached.execute("INSERT INTO t VALUES (1)", ()).await?, 1);
        let _ = cached.metadata().await?;
        assert_eq!(meta_calls.load(Ordering::SeqCst), 1);

        // DDL invalidates cache when sql-parse is enabled
        assert_eq!(cached.execute("CREATE TABLE t2 (id INT)", ()).await?, 1);
        let _ = cached.metadata().await?;
        #[cfg(feature = "sql-parse")]
        assert_eq!(meta_calls.load(Ordering::SeqCst), 2);

        // execute_batch always invalidates cache
        let before = meta_calls.load(Ordering::SeqCst);
        assert_eq!(cached.execute_batch("SELECT 1").await?, 1);
        let _ = cached.metadata().await?;
        assert_eq!(meta_calls.load(Ordering::SeqCst), before + 1);

        // Manual invalidate
        let before = meta_calls.load(Ordering::SeqCst);
        cached.invalidate();
        let _ = cached.metadata().await?;
        assert_eq!(meta_calls.load(Ordering::SeqCst), before + 1);

        // TTL expiry refreshes cache
        let before = meta_calls.load(Ordering::SeqCst);
        cached.timestamp = cached.timestamp.checked_sub(5.minutes())?;
        let _ = cached.metadata().await?;
        assert_eq!(meta_calls.load(Ordering::SeqCst), before + 1);

        // Pass-through methods
        let stmt = cached.prepare("SELECT 1").await?;
        assert_eq!(cached.execute_prepared(&stmt, ()).await?, 1);
        let ddl_stmt = cached.prepare("ALTER TABLE t ADD COLUMN x INT").await?;
        let before_ddl = meta_calls.load(Ordering::SeqCst);
        assert_eq!(cached.execute_prepared(&ddl_stmt, ()).await?, 1);
        let _ = cached.metadata().await?;
        #[cfg(feature = "sql-parse")]
        assert_eq!(meta_calls.load(Ordering::SeqCst), before_ddl + 1);
        #[cfg(not(feature = "sql-parse"))]
        let _ = before_ddl;
        let mut r = cached.query_prepared(&stmt, ()).await?;
        assert_eq!(r.fetch_one_as::<(i64,)>().await?, (1,));
        drop(r);
        let mut r2 = cached.query("SELECT 1", ()).await?;
        assert_eq!(r2.fetch_one_as::<(i64,)>().await?, (1,));
        drop(r2);
        assert!(cached.is_healthy().await);
        cached.close().await?;
        #[cfg(feature = "sql-parse")]
        assert_sql_parse_connection(&cached);
        Ok(())
    }

    #[tokio::test]
    async fn test_mock_connection_all_expectations_and_defaults() -> Result<()> {
        let mut empty_mock = MockConnection::default();
        assert_eq!(format!("{empty_mock:?}"), "MockConnection");
        assert_eq!(empty_mock.url(), "");
        assert!(empty_mock.execute("SELECT 1", ()).await.is_err());
        assert!(empty_mock.query("SELECT 1", ()).await.is_err());
        empty_mock.close().await?;
        let _ = empty_mock.metadata().await?;
        #[cfg(feature = "sql-parse")]
        assert_eq!(empty_mock.parse_sql("SELECT 1"), StatementMetadata::Query);
        #[cfg(feature = "sql-parse")]
        assert_eq!(
            empty_mock.parse_sql("SELECT ??? bad"),
            StatementMetadata::Query
        );
        #[cfg(feature = "sql-parse")]
        assert_eq!(empty_mock.parse_sql("???"), StatementMetadata::Unknown);

        let mut mock = MockConnection::new();
        mock.expect_execute()
            .with("DELETE FROM t", vec![])
            .returning(|_, _| Ok(3));
        assert!(mock.execute("WRONG SQL", ()).await.is_err());
        assert_eq!(mock.execute("DELETE FROM t", ()).await?, 3);

        mock.expect_close()
            .returning(|| Err(Error::connection("close failed")));
        assert!(mock.close().await.is_err());

        #[cfg(feature = "sql-parse")]
        mock.expect_parse_sql()
            .with("CUSTOM")
            .returning(|_| StatementMetadata::DDL);
        #[cfg(feature = "sql-parse")]
        assert_eq!(mock.parse_sql("CUSTOM"), StatementMetadata::DDL);
        Ok(())
    }

    #[test]
    fn test_validate_savepoint_name() {
        assert!(validate_savepoint_name("sp1").is_ok());
        assert!(validate_savepoint_name("_sp_2").is_ok());
        assert!(validate_savepoint_name("").is_err());
        assert!(validate_savepoint_name("1sp").is_err());
        assert!(validate_savepoint_name("sp; DROP TABLE x").is_err());
    }

    #[derive(Debug, Default)]
    struct ScriptedTypedConn {
        dirty: bool,
        fail_sql: Option<&'static str>,
    }

    impl TypedConnection for ScriptedTypedConn {
        type QueryResult<'c> = crate::result::MemoryQueryResult;

        fn url(&self) -> &'static str {
            "scripted://"
        }

        fn is_dirty(&self) -> bool {
            self.dirty
        }

        fn mark_dirty(&mut self) {
            self.dirty = true;
        }

        fn execute_refs<'c, 'p>(
            &'c mut self,
            sql: &'p str,
            params: &'p [ValueRef<'p>],
        ) -> impl Future<Output = Result<u64>> + Send
        where
            'c: 'p,
        {
            if self.fail_sql == Some(sql) {
                return std::future::ready(Err(Error::query(format!("forced failure on {sql}"))));
            }
            std::future::ready(Ok(params.len() as u64))
        }

        fn query_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [ValueRef<'p>],
        ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
        where
            'c: 'p,
        {
            std::future::ready(Ok(crate::result::MemoryQueryResult::new(
                vec!["v".to_string()],
                vec![vec![Value::I64(9)]],
            )))
        }
    }

    #[derive(Debug, Default)]
    struct MinimalTypedTx {
        committed: bool,
    }

    impl TypedTransaction for MinimalTypedTx {
        type QueryResult<'t> = crate::result::MemoryQueryResult;

        fn execute_refs<'t, 'p>(
            &'t mut self,
            _sql: &'p str,
            params: &'p [ValueRef<'p>],
        ) -> impl Future<Output = Result<u64>> + Send
        where
            't: 'p,
        {
            std::future::ready(Ok(params.len() as u64))
        }

        fn query_refs<'t, 'p>(
            &'t mut self,
            _sql: &'p str,
            _params: &'p [ValueRef<'p>],
        ) -> impl Future<Output = Result<Self::QueryResult<'t>>> + Send
        where
            't: 'p,
        {
            std::future::ready(Ok(crate::result::MemoryQueryResult::new(
                vec!["v".to_string()],
                vec![vec![Value::I64(11)]],
            )))
        }

        fn commit(mut self) -> impl Future<Output = Result<()>> + Send {
            self.committed = true;
            std::future::ready(Ok(()))
        }

        fn rollback(self) -> impl Future<Output = Result<()>> + Send {
            std::future::ready(Ok(()))
        }
    }

    #[derive(Debug, Default)]
    struct ScriptedDynConn {
        dirty: bool,
        fail_sql: Option<&'static str>,
    }

    impl Connection for ScriptedDynConn {
        fn url(&self) -> &'static str {
            "scripted-dyn://"
        }

        fn is_dirty(&self) -> bool {
            self.dirty
        }

        fn mark_dirty(&mut self) {
            self.dirty = true;
        }

        fn execute_refs<'c, 'p>(
            &'c mut self,
            sql: &'p str,
            params: &'p [ValueRef<'p>],
        ) -> BoxFuture<'p, Result<u64>>
        where
            'c: 'p,
        {
            let fail = self.fail_sql == Some(sql);
            let len = params.len() as u64;
            Box::pin(async move {
                if fail {
                    return Err(Error::query(format!("forced dyn failure on {sql}")));
                }
                Ok(len)
            })
        }

        fn query_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [ValueRef<'p>],
        ) -> BoxFuture<'p, Result<BoxQueryResult<'c>>>
        where
            'c: 'p,
        {
            Box::pin(async {
                Ok(Box::pin(crate::result::MemoryQueryResult::new(
                    vec!["v".to_string()],
                    vec![vec![Value::I64(13)]],
                )) as BoxQueryResult<'c>)
            })
        }
    }

    #[tokio::test]
    async fn test_typed_transaction_defaults_and_dyn_adapter() -> Result<()> {
        // Default TypedTransaction methods + TypedTransactionExt
        let mut tx = MinimalTypedTx::default();
        assert_eq!(tx.execute("INSERT", (1i32,)).await?, 1);
        let stmt = tx.prepare("SELECT 1").await?;
        assert_eq!(tx.execute_prepared(&stmt, (1i32, 2i32)).await?, 2);
        let mut qr = tx.query_prepared(&stmt, ()).await?;
        assert_eq!(qr.fetch_one_as::<(i64,)>().await?, (11,));
        drop(qr);
        assert_eq!(tx.query_as::<(i64,), _>("SELECT 1", ()).await?, vec![(11,)]);
        assert_eq!(tx.query_one_as::<(i64,), _>("SELECT 1", ()).await?, (11,));
        assert_eq!(
            tx.query_optional_as::<(i64,), _>("SELECT 1", ()).await?,
            Some((11,))
        );
        tx.savepoint("sp1").await?;
        tx.rollback_to_savepoint("sp1").await?;
        tx.release_savepoint("sp1").await?;
        tx.commit().await?;

        // DynTransaction forwarding all Transaction + TransactionExt methods
        let mut dtx: Box<dyn Transaction> =
            Box::new(DynTransaction::new(MinimalTypedTx::default()));
        assert_eq!(dtx.execute("INS", (1i32,)).await?, 1);
        let stmt = dtx.prepare("SELECT 1").await?;
        assert_eq!(dtx.execute_prepared(&stmt, (1i32,)).await?, 1);
        let mut dqr = dtx.query_prepared(&stmt, ()).await?;
        assert_eq!(dqr.fetch_one_as::<(i64,)>().await?, (11,));
        drop(dqr);
        assert_eq!(
            dtx.query_as::<(i64,), _>("SELECT 1", ()).await?,
            vec![(11,)]
        );
        assert_eq!(dtx.query_one_as::<(i64,), _>("SELECT 1", ()).await?, (11,));
        assert_eq!(
            dtx.query_optional_as::<(i64,), _>("SELECT 1", ()).await?,
            Some((11,))
        );
        dtx.savepoint("sp_a").await?;
        dtx.rollback_to_savepoint("sp_a").await?;
        dtx.release_savepoint("sp_a").await?;
        dtx.commit().await?;

        let dtx_rb: Box<dyn Transaction> = Box::new(DynTransaction::new(MinimalTypedTx::default()));
        dtx_rb.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_typed_connection_default_dirty_and_query_with_timeout() -> Result<()> {
        #[derive(Debug)]
        struct BareTypedConn;
        impl TypedConnection for BareTypedConn {
            type QueryResult<'c> = crate::result::MemoryQueryResult;
            fn url(&self) -> &'static str {
                "bare://"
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
                sql: &'p str,
                _params: &'p [ValueRef<'p>],
            ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
            where
                'c: 'p,
            {
                let slow = sql == "SLOW";
                async move {
                    if slow {
                        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
                    }
                    Ok(crate::result::MemoryQueryResult::new(
                        vec!["v".to_string()],
                        vec![vec![Value::I64(1)]],
                    ))
                }
            }
        }
        let mut pure_default = BareTypedConn;
        assert_eq!(pure_default.url(), "bare://");
        assert_eq!(pure_default.execute("NOOP", ()).await?, 0);
        assert!(!pure_default.is_dirty());
        pure_default.mark_dirty();
        pure_default.reset().await?;
        let mut fast_qr = pure_default
            .query_with_timeout("FAST", (), std::time::Duration::from_secs(1))
            .await?;
        assert_eq!(fast_qr.fetch_one_as::<(i64,)>().await?, (1,));
        drop(fast_qr);
        assert!(matches!(
            pure_default
                .query_with_timeout("SLOW", (), std::time::Duration::from_millis(10))
                .await
                .map_err(Error::into_kind),
            Err(crate::ErrorKind::Cancelled(_))
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_typed_sql_transaction_and_default_reset() -> Result<()> {
        let mut bare = ScriptedTypedConn::default();
        assert_eq!(bare.url(), "scripted://");
        assert!(!bare.is_dirty());
        bare.reset().await?;
        bare.mark_dirty();
        assert!(bare.is_dirty());
        assert!(bare.reset().await.is_err());

        // TypedSqlTransaction commit, prepared, savepoints, rollback, drop, error paths
        let mut conn = ScriptedTypedConn::default();
        let mut tx = TypedSqlTransaction::begin(&mut conn).await?;
        assert_eq!(tx.execute("INSERT", (1i32,)).await?, 1);
        let stmt = tx.prepare("SELECT 1").await?;
        assert_eq!(tx.execute_prepared(&stmt, (1i32,)).await?, 1);
        let mut qr = tx.query_prepared(&stmt, ()).await?;
        assert_eq!(qr.fetch_one_as::<(i64,)>().await?, (9,));
        drop(qr);
        assert_eq!(tx.query_one_as::<(i64,), _>("SELECT 1", ()).await?, (9,));
        tx.commit().await?;
        assert!(!conn.is_dirty());

        let tx_rb = TypedSqlTransaction::begin(&mut conn).await?;
        tx_rb.rollback().await?;
        assert!(!conn.is_dirty());

        let tx_drop = TypedSqlTransaction::begin(&mut conn).await?;
        drop(tx_drop);
        assert!(conn.is_dirty());

        // Commit & rollback failures mark connection dirty
        conn.dirty = false;
        conn.fail_sql = Some("COMMIT");
        let tx_fail_commit = TypedSqlTransaction::begin(&mut conn).await?;
        assert!(tx_fail_commit.commit().await.is_err());
        assert!(conn.is_dirty());

        conn.dirty = false;
        conn.fail_sql = Some("ROLLBACK");
        let tx_fail_rb = TypedSqlTransaction::begin(&mut conn).await?;
        assert!(tx_fail_rb.rollback().await.is_err());
        assert!(conn.is_dirty());

        // Default TypedConnection::begin() returns DynTransaction<TypedSqlTransaction>
        conn.dirty = false;
        conn.fail_sql = None;
        let dtx = conn.begin().await?;
        dtx.commit().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_sql_transaction_and_wrapper_forwarding() -> Result<()> {
        // Default Connection::is_dirty/mark_dirty/reset/begin
        let mut min_conn = MinimalDynConn;
        assert!(!min_conn.is_dirty());
        min_conn.mark_dirty();
        min_conn.reset().await?;

        let mut conn = ScriptedDynConn::default();
        assert_eq!(conn.url(), "scripted-dyn://");
        conn.reset().await?;
        conn.mark_dirty();
        assert!(conn.reset().await.is_err());
        conn.dirty = false;

        // Default MockConnection::reset clears dirty flag when no expectation is set
        let mut mock_reset = MockConnection::new();
        mock_reset.reset().await?;
        assert!(!mock_reset.is_dirty());

        mock_reset.mark_dirty();
        assert!(mock_reset.is_dirty());
        mock_reset.reset().await?;
        assert!(!mock_reset.is_dirty());

        // Inherent SqlTransaction methods + commit/rollback/drop + errors
        let mut stx = SqlTransaction::begin(&mut conn).await?;
        assert_eq!(stx.execute("INS", (1i32,)).await?, 1);
        let mut qr = stx.query("SEL", ()).await?;
        assert_eq!(qr.fetch_one_as::<(i64,)>().await?, (13,));
        drop(qr);
        stx.commit().await?;
        assert!(!conn.is_dirty());

        let stx_rb = SqlTransaction::begin(&mut conn).await?;
        stx_rb.rollback().await?;

        let stx_drop = SqlTransaction::begin(&mut conn).await?;
        drop(stx_drop);
        assert!(conn.is_dirty());

        conn.dirty = false;
        conn.fail_sql = Some("COMMIT");
        let fail_commit_tx = SqlTransaction::begin(&mut conn).await?;
        assert!(fail_commit_tx.commit().await.is_err());
        assert!(conn.is_dirty());

        conn.dirty = false;
        conn.fail_sql = Some("ROLLBACK");
        let fail_rollback_tx = SqlTransaction::begin(&mut conn).await?;
        assert!(fail_rollback_tx.rollback().await.is_err());
        assert!(conn.is_dirty());

        // Via dyn Transaction (exercises SqlTransaction::Transaction + default savepoint methods)
        conn.dirty = false;
        conn.fail_sql = None;
        let mut dtx = conn.begin().await?;
        assert_eq!(dtx.execute("INS", (1i32,)).await?, 1);
        let stmt = dtx.prepare("SEL").await?;
        assert_eq!(dtx.execute_prepared(&stmt, (1i32,)).await?, 1);
        let mut qr = dtx.query_prepared(&stmt, ()).await?;
        assert_eq!(qr.fetch_one_as::<(i64,)>().await?, (13,));
        drop(qr);
        assert_eq!(dtx.query_one_as::<(i64,), _>("SEL", ()).await?, (13,));
        dtx.savepoint("sp1").await?;
        dtx.rollback_to_savepoint("sp1").await?;
        dtx.release_savepoint("sp1").await?;
        dtx.commit().await?;

        let dtx2 = conn.begin().await?;
        dtx2.rollback().await?;

        // Adapter forwarding for begin / is_dirty / mark_dirty / reset
        assert_wrapper_tx_and_dirty_forwarding().await?;
        Ok(())
    }

    async fn assert_wrapper_tx_and_dirty_forwarding() -> Result<()> {
        let mut dyn_conn = DynConnection::new(DummyTypedConn {
            url: "dummy://".to_string(),
            dirty: false,
        });
        assert!(!dyn_conn.is_dirty());
        dyn_conn.mark_dirty();
        assert!(dyn_conn.is_dirty());
        dyn_conn.reset().await?;
        assert!(!dyn_conn.is_dirty());
        let tx = dyn_conn.begin().await?;
        tx.commit().await?;

        let mut inner = DummyTypedConn {
            url: "dummy-ref://".to_string(),
            dirty: false,
        };
        let mut conn_ref = DynConnectionRef(&mut inner);
        assert!(!conn_ref.is_dirty());
        conn_ref.mark_dirty();
        assert!(conn_ref.is_dirty());
        conn_ref.reset().await?;
        assert!(!conn_ref.is_dirty());
        let tx = conn_ref.begin().await?;
        tx.commit().await?;

        let mut scoped = ScopedConnection::new(Box::new(dyn_conn), ());
        assert!(!scoped.is_dirty());
        scoped.mark_dirty();
        assert!(scoped.is_dirty());
        scoped.reset().await?;
        let tx = scoped.begin().await?;
        tx.commit().await?;

        let mut cached = CachedMetadataConnection::new(Box::new(scoped));
        assert!(!cached.is_dirty());
        cached.mark_dirty();
        assert!(cached.is_dirty());
        cached.reset().await?;
        let tx = cached.begin().await?;
        tx.commit().await?;
        Ok(())
    }
}
