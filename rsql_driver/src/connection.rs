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
use sqlparser::ast::{
    AccessExpr, ArrayElemTypeDef, ColumnDef, ColumnOption, ColumnPolicy, ConnectByKind,
    DataType as SqlDataType, Distinct, EnumMember, Expr, ExprWithAlias, Function, FunctionArg,
    FunctionArgExpr, FunctionArgumentClause, FunctionArguments, GroupByExpr, GroupByWithModifier,
    HavingBound, Ident, IdentityPropertyFormatKind, IdentityPropertyKind, InTarget, Join,
    JoinConstraint, JoinOperator, JsonPath, JsonPathElem, JsonTableColumn, LimitClause,
    ListAggOnOverflow, NamedWindowExpr, ObjectName, ObjectNamePart, OrderByExpr, OrderByKind,
    PipeOperator, PivotValueSource, Query, Select, SelectItem, SelectItemQualifiedWildcardKind,
    SequenceOptions, SetExpr, ShowStatementFilter, ShowStatementFilterPosition,
    ShowStatementOptions, SqlOption, Statement as SqlStatement, StructField, Subscript, TableAlias,
    TableFactor, TableFunctionArgs, TableSample, TableSampleKind, TableVersion, TableWithJoins,
    TopQuantity, WildcardAdditionalOptions, WindowFrame, WindowFrameBound, WindowSpec, WindowType,
    XmlNamespaceDefinition, XmlPassingClause, XmlTableColumn, XmlTableColumnOption,
};
#[cfg(feature = "sql-parse")]
use sqlparser::dialect::{
    BigQueryDialect, ClickHouseDialect, DatabricksDialect, Dialect, DuckDbDialect, GenericDialect,
    MsSqlDialect, MySqlDialect, PostgreSqlDialect, RedshiftSqlDialect, SnowflakeDialect,
};
#[cfg(feature = "sql-parse")]
use sqlparser::parser::Parser;
#[cfg(feature = "sql-parse")]
use sqlparser::tokenizer::{Token, Tokenizer};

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
/// Preserves single-quoted strings (`''`), double-quoted identifiers (`""`), SQL Server
/// `[bracketed]` identifiers (`]]`), `--` line comments, and nested `/* ... */` block comments.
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

#[derive(Clone, Copy, Eq, PartialEq)]
enum PrevKeyword {
    None,
    Fetch,
    Time,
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
        "BETWEEN",
        "BOTH",
        "BY",
        "CASE",
        "CAST",
        "COLLATE",
        "DELETE",
        "DISTINCT",
        "DO",
        "ELSE",
        "ESCAPE",
        "EXISTS",
        "FETCH",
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
        "SELECT",
        "SET",
        "SIMILAR",
        "SOME",
        "THEN",
        "TO",
        "TRAILING",
        "UPDATE",
        "USING",
        "VALUES",
        "WHEN",
        "WHERE",
        "WITHIN",
        "XOR",
    ];
    KEYWORDS.iter().any(|kw| kw.eq_ignore_ascii_case(word))
}

fn scan_bracket_quoted(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        if b == b']' {
            if bytes.get(i + 1) == Some(&b']') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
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
    prev_keyword: PrevKeyword,
) -> (usize, PrevToken, PrevKeyword) {
    let first = bytes.get(start).copied().unwrap_or_default();
    if postgres_mode && (first == b'E' || first == b'e') && bytes.get(start + 1) == Some(&b'\'') {
        return (
            scan_single_quoted(bytes, start + 1, true),
            PrevToken::ValueExpr,
            PrevKeyword::None,
        );
    }
    let mut end = start + 1;
    while bytes
        .get(end)
        .is_some_and(|&ch| ch.is_ascii_alphanumeric() || ch == b'_' || ch >= 0x80)
    {
        end += 1;
    }
    let (token, next_keyword) =
        sql.get(start..end)
            .map_or((PrevToken::ValueExpr, PrevKeyword::None), |word| {
                let contextual_expr = matches!(prev_keyword, PrevKeyword::Fetch)
                    && (word.eq_ignore_ascii_case("FIRST") || word.eq_ignore_ascii_case("NEXT"))
                    || matches!(prev_keyword, PrevKeyword::Time)
                        && word.eq_ignore_ascii_case("ZONE");
                let token = if contextual_expr || is_expr_introducing_keyword(word) {
                    PrevToken::ExpectsExpr
                } else {
                    PrevToken::ValueExpr
                };
                let next_kw = if word.eq_ignore_ascii_case("FETCH") {
                    PrevKeyword::Fetch
                } else if word.eq_ignore_ascii_case("TIME") {
                    PrevKeyword::Time
                } else {
                    PrevKeyword::None
                };
                (token, next_kw)
            });
    (end, token, next_keyword)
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
    let mut prev_keyword = PrevKeyword::None;
    let mut i = 0usize;

    while let Some(&b) = bytes.get(i) {
        let (end, next_token, next_keyword) = match b {
            b'\'' => (
                scan_single_quoted(bytes, i, false),
                PrevToken::ValueExpr,
                PrevKeyword::None,
            ),
            b'"' => (
                scan_double_quoted(bytes, i),
                PrevToken::ValueExpr,
                PrevKeyword::None,
            ),
            b'[' if !postgres_mode => (
                scan_bracket_quoted(bytes, i),
                PrevToken::ValueExpr,
                PrevKeyword::None,
            ),
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                (scan_line_comment(bytes, i), prev_token, prev_keyword)
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                (scan_block_comment(bytes, i), prev_token, prev_keyword)
            }
            b'$' if postgres_mode => {
                let (end, tok) = scan_dollar_token(bytes, i);
                (end, tok, PrevKeyword::None)
            }
            b'?' => {
                let (next_i, tok) = state.push_question_mark(bytes, i, prev_token);
                prev_token = tok;
                prev_keyword = PrevKeyword::None;
                i = next_i;
                continue;
            }
            c if c.is_ascii_whitespace() => (i + 1, prev_token, prev_keyword),
            b')' | b']' => (i + 1, PrevToken::ValueExpr, PrevKeyword::None),
            c if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 => {
                scan_word_or_escape_str(sql, bytes, i, postgres_mode, prev_keyword)
            }
            c if c.is_ascii_digit() => {
                let mut end = i + 1;
                while bytes
                    .get(end)
                    .is_some_and(|&ch| ch.is_ascii_alphanumeric() || ch == b'.')
                {
                    end += 1;
                }
                (end, PrevToken::ValueExpr, PrevKeyword::None)
            }
            _ => (i + 1, PrevToken::ExpectsExpr, PrevKeyword::None),
        };
        state.result.push_str(sql.get(i..end).unwrap_or_default());
        prev_token = next_token;
        prev_keyword = next_keyword;
        i = end;
    }

    if state.modified {
        Cow::Owned(state.result)
    } else {
        Cow::Borrowed(sql)
    }
}

#[cfg(feature = "sql-parse")]
#[derive(Clone, Copy, Eq, PartialEq)]
enum DollarQuoteMode {
    None,
    UntaggedOnly,
    TaggedAndUntagged,
}

#[cfg(feature = "sql-parse")]
fn dollar_quote_mode(dialect: &dyn Dialect) -> DollarQuoteMode {
    if dialect.is::<PostgreSqlDialect>()
        || dialect.is::<DuckDbDialect>()
        || dialect.is::<ClickHouseDialect>()
        || dialect.is::<RedshiftSqlDialect>()
    {
        DollarQuoteMode::TaggedAndUntagged
    } else if dialect.is::<SnowflakeDialect>() {
        DollarQuoteMode::UntaggedOnly
    } else {
        DollarQuoteMode::None
    }
}

#[cfg(feature = "sql-parse")]
fn parse_dollar_tag_for_mode(bytes: &[u8], start: usize, mode: DollarQuoteMode) -> Option<usize> {
    match mode {
        DollarQuoteMode::TaggedAndUntagged => parse_ascii_dollar_tag(bytes, start),
        DollarQuoteMode::UntaggedOnly => (bytes.get(start) == Some(&b'$')
            && bytes.get(start + 1) == Some(&b'$'))
        .then_some(start + 2),
        DollarQuoteMode::None => None,
    }
}

#[cfg(feature = "sql-parse")]
fn parse_sqlparser_dollar_tag(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    if bytes.get(start + 1) == Some(&b'$') {
        return Some(start + 2);
    }
    let mut j = start + 1;
    while let Some(&b) = bytes.get(j) {
        if b == b'$' {
            return (j > start + 1).then_some(j + 1);
        }
        if b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80 {
            j += 1;
        } else {
            return None;
        }
    }
    None
}

#[cfg(feature = "sql-parse")]
fn parse_ascii_dollar_tag(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'$') {
        return None;
    }
    let next = *bytes.get(start + 1)?;
    if next == b'$' {
        return Some(start + 2);
    }
    if !(next.is_ascii_alphabetic() || next == b'_') {
        return None;
    }
    let mut j = start + 2;
    while let Some(&b) = bytes.get(j) {
        if b == b'$' {
            return Some(j + 1);
        }
        if b.is_ascii_alphanumeric() || b == b'_' {
            j += 1;
        } else {
            return None;
        }
    }
    None
}

#[cfg(feature = "sql-parse")]
#[derive(Clone, Copy)]
struct QuotedScanOptions {
    backslash_escape: bool,
    reject_backslash_quote: bool,
    reject_doubled_quote: bool,
}

#[cfg(feature = "sql-parse")]
#[derive(Clone, Copy)]
struct IdentScanOptions {
    reject_backslash_quote: bool,
    reject_doubled_quote: bool,
    on_hash_line: bool,
}

#[cfg(feature = "sql-parse")]
fn scan_checked_hex_string(
    bytes: &[u8],
    start: usize,
    reject_doubled_quote: bool,
    on_hash_line: bool,
) -> Option<usize> {
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        if b == b'\\' {
            // `sqlparser` unconditionally enables backslash escaping in `x'...'`/`X'...'` across
            // all dialects, whereas valid hex literals never contain backslashes.
            return None;
        }
        if b == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                if reject_doubled_quote {
                    return None;
                }
                i += 2;
                continue;
            }
            let end = i + 1;
            if on_hash_line && slice_has_line_break(bytes, start, end) {
                return None;
            }
            return Some(end);
        }
        i += 1;
    }
    None
}

#[cfg(feature = "sql-parse")]
fn scan_checked_triple_quoted(
    bytes: &[u8],
    start: usize,
    quote: u8,
    backslash_escape: bool,
    on_hash_line: bool,
) -> Option<usize> {
    let mut i = start + 3;
    while let Some(&b) = bytes.get(i) {
        if b == b'\\' {
            if backslash_escape {
                bytes.get(i + 1)?;
                i += 2;
                continue;
            }
            // Fail closed when a backslash immediately precedes a matching quote in raw/byte
            // triple-quoted literals (e.g., BigQuery r'''\''' or b'''\'''), because BigQuery
            // treats odd backslash runs before quotes as escaping the quote while sqlparser does
            // not.
            if bytes.get(i + 1) == Some(&quote) {
                return None;
            }
        }
        if b == quote && bytes.get(i + 1) == Some(&quote) && bytes.get(i + 2) == Some(&quote) {
            if bytes.get(i + 3) == Some(&quote) {
                return None;
            }
            let end = i + 3;
            if on_hash_line && slice_has_line_break(bytes, start, end) {
                return None;
            }
            return Some(end);
        }
        i += 1;
    }
    None
}

#[cfg(feature = "sql-parse")]
fn scan_checked_oracle_quote_delimited(
    bytes: &[u8],
    quote_start: usize,
    on_hash_line: bool,
) -> Option<usize> {
    let delim = *bytes.get(quote_start + 1)?;
    if matches!(delim, b' ' | b'\t' | b'\r' | b'\n') {
        return None;
    }
    let end_delim = match delim {
        b'[' => b']',
        b'{' => b'}',
        b'<' => b'>',
        b'(' => b')',
        other => other,
    };
    let mut i = quote_start + 2;
    while let Some(&b) = bytes.get(i) {
        if b == end_delim && bytes.get(i + 1) == Some(&b'\'') {
            let end = i + 2;
            if on_hash_line && slice_has_line_break(bytes, quote_start, end) {
                return None;
            }
            return Some(end);
        }
        i += 1;
    }
    None
}

#[cfg(feature = "sql-parse")]
fn scan_checked_bracket_ident(
    bytes: &[u8],
    start: usize,
    allow_escaped_close: bool,
    on_hash_line: bool,
) -> Option<usize> {
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        if b == b']' {
            if bytes.get(i + 1) == Some(&b']') {
                if !allow_escaped_close {
                    return None;
                }
                i += 2;
                continue;
            }
            let end = i + 1;
            if on_hash_line && slice_has_line_break(bytes, start, end) {
                return None;
            }
            return Some(end);
        }
        i += 1;
    }
    None
}

#[cfg(feature = "sql-parse")]
fn scan_checked_nested_bracket_ident(
    dialect: &dyn Dialect,
    sql: &str,
    bytes: &[u8],
    start: usize,
) -> Option<usize> {
    let tail = sql.get(start..)?;
    match dialect.peek_nested_delimited_identifier_quotes(tail.chars().peekable()) {
        None | Some(('[', Some(_))) => Some(start + 1),
        Some(('[', None)) => {
            let mut i = start + 1;
            while let Some(&b) = bytes.get(i) {
                if b == b']' {
                    if bytes.get(i + 1) == Some(&b']') {
                        return None;
                    }
                    return Some(i + 1);
                }
                if !(b.is_ascii_alphanumeric() || b == b'_') {
                    return None;
                }
                i += 1;
            }
            None
        }
        Some(_) => None,
    }
}

#[cfg(feature = "sql-parse")]
fn is_raw_string_prefix(dialect: &dyn Dialect, word: &[u8]) -> bool {
    (word.eq_ignore_ascii_case(b"r")
        || word.eq_ignore_ascii_case(b"rb")
        || word.eq_ignore_ascii_case(b"br"))
        && (dialect.is::<BigQueryDialect>() || dialect.is::<GenericDialect>())
}

#[cfg(feature = "sql-parse")]
fn is_byte_string_prefix(dialect: &dyn Dialect, word: &[u8]) -> bool {
    word.eq_ignore_ascii_case(b"b")
        && (dialect.is::<BigQueryDialect>()
            || dialect.is::<PostgreSqlDialect>()
            || dialect.is::<MySqlDialect>()
            || dialect.is::<GenericDialect>())
}

#[cfg(feature = "sql-parse")]
fn scan_checked_prefixed_single_quote(
    dialect: &dyn Dialect,
    bytes: &[u8],
    word: &[u8],
    quote_start: usize,
    opts: IdentScanOptions,
) -> Option<usize> {
    if word.eq_ignore_ascii_case(b"x") {
        return scan_checked_hex_string(
            bytes,
            quote_start,
            opts.reject_doubled_quote,
            opts.on_hash_line,
        );
    }

    if word.eq_ignore_ascii_case(b"e") {
        let allow_escape_string =
            dialect.supports_string_escape_constant() && !opts.reject_backslash_quote;
        let use_backslash = dialect.supports_string_escape_constant()
            || dialect.supports_string_literal_backslash_escape();
        return scan_checked_quoted(
            bytes,
            quote_start,
            b'\'',
            QuotedScanOptions {
                backslash_escape: use_backslash,
                reject_backslash_quote: !allow_escape_string,
                reject_doubled_quote: opts.reject_doubled_quote,
            },
        )
        .filter(|&end| !(opts.on_hash_line && slice_has_line_break(bytes, quote_start, end)));
    }

    if dialect.supports_quote_delimited_string()
        && (word.eq_ignore_ascii_case(b"q") || word.eq_ignore_ascii_case(b"nq"))
    {
        if dialect.is::<GenericDialect>() {
            return None;
        }
        return scan_checked_oracle_quote_delimited(bytes, quote_start, opts.on_hash_line);
    }

    let is_raw = is_raw_string_prefix(dialect, word);
    let is_byte = is_byte_string_prefix(dialect, word);
    if (is_raw || (is_byte && dialect.supports_triple_quoted_string()))
        && bytes.get(quote_start..quote_start + 3) == Some(b"'''")
    {
        if dialect.is::<GenericDialect>() {
            return None;
        }
        return scan_checked_triple_quoted(bytes, quote_start, b'\'', false, opts.on_hash_line);
    }

    let use_backslash = !is_raw && !is_byte && dialect.supports_string_literal_backslash_escape();
    scan_checked_quoted(
        bytes,
        quote_start,
        b'\'',
        QuotedScanOptions {
            backslash_escape: use_backslash,
            reject_backslash_quote: is_raw || is_byte || opts.reject_backslash_quote,
            reject_doubled_quote: opts.reject_doubled_quote,
        },
    )
    .filter(|&end| !(opts.on_hash_line && slice_has_line_break(bytes, quote_start, end)))
}

#[cfg(feature = "sql-parse")]
fn scan_checked_ident_or_prefixed_string(
    dialect: &dyn Dialect,
    sql: &str,
    bytes: &[u8],
    start: usize,
    opts: IdentScanOptions,
) -> Option<usize> {
    let ident_allows_dollar = dialect.is_identifier_part('$');
    let first_ch = sql.get(start..)?.chars().next()?;
    // Reject non-ASCII non-alphabetic characters (e.g., NBSP `\u{00A0}` or symbols like `§`)
    // outside strings/comments because PostgreSQL/DuckDB treat raw `>= 0x80` bytes as identifier
    // characters whereas `sqlparser` splits tokens on Unicode whitespace or non-alphanumerics.
    if !first_ch.is_ascii() && !first_ch.is_alphabetic() {
        return None;
    }
    let mut word_end = start + first_ch.len_utf8();
    while let Some(ch) = sql.get(word_end..).and_then(|s| s.chars().next()) {
        let is_part = if ch.is_ascii() {
            ch.is_ascii_alphanumeric() || ch == '_' || (ident_allows_dollar && ch == '$')
        } else {
            ch.is_alphanumeric()
        };
        if is_part {
            word_end += ch.len_utf8();
        } else {
            break;
        }
    }
    let word = bytes.get(start..word_end)?;

    // Unicode string literals (`u&'...'` / `U&'...'`).
    if word.eq_ignore_ascii_case(b"u") && bytes.get(word_end..word_end + 2) == Some(b"&'") {
        let quote_start = word_end + 1;
        return scan_checked_quoted(
            bytes,
            quote_start,
            b'\'',
            QuotedScanOptions {
                backslash_escape: false,
                reject_backslash_quote: true,
                reject_doubled_quote: opts.reject_doubled_quote,
            },
        )
        .filter(|&end| !(opts.on_hash_line && slice_has_line_break(bytes, quote_start, end)));
    }
    // Fail closed on PostgreSQL Unicode escaped quoted identifiers (`u&"..."` / `U&"..."`),
    // which `sqlparser` splits as `u & "..."` and can obfuscate blocked admin function names.
    if word.eq_ignore_ascii_case(b"u") && bytes.get(word_end..word_end + 2) == Some(b"&\"") {
        return None;
    }

    match bytes.get(word_end) {
        Some(b'\'') => scan_checked_prefixed_single_quote(dialect, bytes, word, word_end, opts),
        Some(b'"')
            if is_raw_string_prefix(dialect, word) || is_byte_string_prefix(dialect, word) =>
        {
            if (is_raw_string_prefix(dialect, word) || dialect.supports_triple_quoted_string())
                && bytes.get(word_end..word_end + 3) == Some(b"\"\"\"")
            {
                if dialect.is::<GenericDialect>() {
                    return None;
                }
                return scan_checked_triple_quoted(bytes, word_end, b'"', false, opts.on_hash_line);
            }
            scan_checked_quoted(
                bytes,
                word_end,
                b'"',
                QuotedScanOptions {
                    backslash_escape: false,
                    reject_backslash_quote: true,
                    reject_doubled_quote: opts.reject_doubled_quote,
                },
            )
            .filter(|&end| !(opts.on_hash_line && slice_has_line_break(bytes, word_end, end)))
        }
        _ => Some(word_end),
    }
}

#[cfg(feature = "sql-parse")]
fn scan_checked_dash_comment(
    bytes: &[u8],
    i: usize,
    require_comment_ws: bool,
    on_hash_line: &mut bool,
) -> Option<usize> {
    let has_ws_or_eof = bytes
        .get(i + 2)
        .is_none_or(|&next| matches!(next, b' ' | b'\t' | b'\n' | b'\r'));
    if require_comment_ws && !has_ws_or_eof {
        None
    } else {
        scan_checked_line_comment(bytes, i + 2, on_hash_line)
    }
}

#[cfg(feature = "sql-parse")]
fn starts_custom_binop(dialect: &dyn Dialect, bytes: &[u8], i: usize, b: u8) -> bool {
    if !dialect.is_custom_operator_part(char::from(b)) {
        return false;
    }
    matches!(b, b'-' | b'%' | b'|' | b'<' | b'>' | b'&' | b'~' | b'#')
        || (b == b'@' && bytes.get(i + 1) == Some(&b'-'))
}

#[cfg(feature = "sql-parse")]
fn scan_checked_slash(
    dialect: &dyn Dialect,
    bytes: &[u8],
    i: usize,
    prev_custom_op_part: bool,
    on_hash_line: &mut bool,
) -> (Option<usize>, bool) {
    match bytes.get(i + 1) {
        Some(b'/') if dialect.is::<SnowflakeDialect>() => (
            (!prev_custom_op_part)
                .then(|| scan_checked_line_comment(bytes, i + 2, on_hash_line))
                .flatten(),
            false,
        ),
        Some(b'/') if dialect.is::<DuckDbDialect>() => (
            (!prev_custom_op_part && !matches!(bytes.get(i + 2), Some(b'*' | b'/')))
                .then_some(i + 2),
            false,
        ),
        // Fail closed on `//` for PostgreSqlDialect (shared with H2, where `//` starts a
        // line comment while sqlparser folds `-//` into a custom binary operator),
        // ClickHouseDialect, GenericDialect, and all other dialects.
        Some(b'/') => (None, false),
        Some(b'*') => (
            (!prev_custom_op_part)
                .then(|| scan_checked_block_comment(bytes, i, *on_hash_line))
                .flatten(),
            false,
        ),
        _ => (
            Some(i + 1),
            prev_custom_op_part && dialect.is_custom_operator_part('/'),
        ),
    }
}

#[cfg(feature = "sql-parse")]
fn backtick_body_has_unsafe_delimiters(bytes: &[u8], start: usize, end: usize) -> bool {
    let Some(body) = bytes.get(start + 1..end.saturating_sub(1)) else {
        return true;
    };
    body.iter()
        .any(|&b| matches!(b, b';' | b'\'' | b'"' | b'[' | b'#' | b'\\' | b'$'))
        || body
            .windows(2)
            .any(|pair| matches!(pair, b"--" | b"/*" | b"//"))
}

#[cfg(feature = "sql-parse")]
fn scan_checked_quote_token(
    dialect: &dyn Dialect,
    bytes: &[u8],
    i: usize,
    quote: u8,
    opts: IdentScanOptions,
) -> Option<usize> {
    if quote == b'`' {
        let reject_backslash_backtick = dialect.is::<GenericDialect>()
            || dialect.is::<BigQueryDialect>()
            || dialect.is::<ClickHouseDialect>();
        return scan_checked_quoted(
            bytes,
            i,
            b'`',
            QuotedScanOptions {
                backslash_escape: false,
                reject_backslash_quote: reject_backslash_backtick,
                reject_doubled_quote: dialect.is::<BigQueryDialect>(),
            },
        )
        .filter(|&end| {
            !(opts.on_hash_line && slice_has_line_break(bytes, i, end)
                || dialect.is::<GenericDialect>()
                    && backtick_body_has_unsafe_delimiters(bytes, i, end))
        });
    }
    let is_string_quote = quote == b'\'' || !dialect.is_delimited_identifier_start('"');
    let use_backslash = is_string_quote && dialect.supports_string_literal_backslash_escape();
    if is_string_quote
        && dialect.supports_triple_quoted_string()
        && bytes.get(i..i + 3) == Some(&[quote, quote, quote])
    {
        scan_checked_triple_quoted(bytes, i, quote, use_backslash, opts.on_hash_line)
    } else {
        scan_checked_quoted(
            bytes,
            i,
            quote,
            QuotedScanOptions {
                backslash_escape: use_backslash,
                reject_backslash_quote: opts.reject_backslash_quote,
                reject_doubled_quote: is_string_quote && opts.reject_doubled_quote,
            },
        )
        .filter(|&end| !(opts.on_hash_line && slice_has_line_break(bytes, i, end)))
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_lexically_safe(dialect: &dyn Dialect, sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let reject_backtick = dialect.is::<RedshiftSqlDialect>()
        || dialect.is::<DuckDbDialect>()
        || dialect.is::<SnowflakeDialect>();
    let backtick_is_ident = dialect.is_delimited_identifier_start('`');
    let bracket_ident = dialect.is_delimited_identifier_start('[');
    let nested_bracket_ident = dialect.is_nested_delimited_identifier_start('[');
    let reject_backslash_quote = dialect.is::<GenericDialect>()
        || dialect.is::<MySqlDialect>()
        || dialect.is::<RedshiftSqlDialect>()
        || dialect.is::<DatabricksDialect>()
        || dialect.is::<ClickHouseDialect>();
    let reject_doubled_quote =
        dialect.is::<BigQueryDialect>() || dialect.supports_triple_quoted_string();
    let dollar_quoting = dollar_quote_mode(dialect);
    let require_comment_ws =
        dialect.requires_single_line_comment_whitespace() || dialect.is::<GenericDialect>();
    let mut i = 0usize;
    let mut on_hash_line = false;
    let mut prev_custom_op_part = false;

    while let Some(&b) = bytes.get(i) {
        let scan_opts = IdentScanOptions {
            reject_backslash_quote,
            reject_doubled_quote,
            on_hash_line,
        };
        let (next_i, next_custom_op_part) = match b {
            b'\n' => {
                on_hash_line = false;
                (Some(i + 1), false)
            }
            b'\r' if bytes.get(i + 1) == Some(&b'\n') => {
                on_hash_line = false;
                (Some(i + 2), false)
            }
            // Bare CR terminates `#` comments in BigQuery/Snowflake, whereas sqlparser swallows it
            // on non-PostgreSQL dialects. Fail closed.
            b'\r' if on_hash_line => (None, false),
            b'#' if dialect.supports_hash_comment()
                && (!dialect.requires_hash_comment_space()
                    || matches!(bytes.get(i + 1), Some(b' ' | b'!'))) =>
            {
                (
                    (!prev_custom_op_part)
                        .then(|| scan_checked_line_comment(bytes, i + 1, &mut on_hash_line))
                        .flatten(),
                    false,
                )
            }
            b'#' => {
                on_hash_line = true;
                (Some(i + 1), dialect.is_custom_operator_part('#'))
            }
            b'\'' | b'"' => (
                scan_checked_quote_token(dialect, bytes, i, b, scan_opts),
                false,
            ),
            b'`' if reject_backtick => (None, false),
            b'`' if backtick_is_ident => (
                scan_checked_quote_token(dialect, bytes, i, b'`', scan_opts),
                false,
            ),
            b'[' if bracket_ident => (
                scan_checked_bracket_ident(bytes, i, dialect.is::<MsSqlDialect>(), on_hash_line),
                false,
            ),
            b'[' if nested_bracket_ident => (
                scan_checked_nested_bracket_ident(dialect, sql, bytes, i),
                false,
            ),
            c if c.is_ascii_alphabetic() || c == b'_' || c >= 0x80 => (
                scan_checked_ident_or_prefixed_string(dialect, sql, bytes, i, scan_opts),
                false,
            ),
            b'$' if parse_sqlparser_dollar_tag(bytes, i).is_some() => (
                parse_dollar_tag_for_mode(bytes, i, dollar_quoting).and_then(|tag_end| {
                    scan_checked_dollar_quoted(bytes, i, tag_end, on_hash_line)
                }),
                false,
            ),
            b'-' if bytes.get(i + 1) == Some(&b'-') => (
                (!prev_custom_op_part)
                    .then(|| {
                        scan_checked_dash_comment(bytes, i, require_comment_ws, &mut on_hash_line)
                    })
                    .flatten(),
                false,
            ),
            b'/' => scan_checked_slash(dialect, bytes, i, prev_custom_op_part, &mut on_hash_line),
            _ => (
                Some(i + 1),
                starts_custom_binop(dialect, bytes, i, b)
                    || (prev_custom_op_part && dialect.is_custom_operator_part(char::from(b))),
            ),
        };
        let Some(end) = next_i else {
            return false;
        };
        prev_custom_op_part = next_custom_op_part;
        i = end;
    }
    true
}

#[cfg(feature = "sql-parse")]
fn scan_checked_line_comment(
    bytes: &[u8],
    body_start: usize,
    on_hash_line: &mut bool,
) -> Option<usize> {
    let mut i = body_start;
    while let Some(&c) = bytes.get(i) {
        i += 1;
        if c == b'\n' {
            *on_hash_line = false;
            return Some(i);
        }
        if c == b'\r' {
            if bytes.get(i) == Some(&b'\n') {
                *on_hash_line = false;
                return Some(i + 1);
            }
            // Bare CR terminates `--` comments in PostgreSQL and `#` comments in
            // BigQuery/Snowflake, whereas MySQL/SQLite/sqlparser handle it differently.
            return None;
        }
    }
    Some(i)
}

#[cfg(feature = "sql-parse")]
fn scan_checked_block_comment(bytes: &[u8], start: usize, on_hash_line: bool) -> Option<usize> {
    // Fail closed on MySQL (`/*!...*/`) and MariaDB (`/*M!...*/`) executable comments.
    if bytes.get(start + 2) == Some(&b'!')
        || bytes
            .get(start + 2..start + 4)
            .is_some_and(|tag| tag.eq_ignore_ascii_case(b"M!"))
    {
        return None;
    }
    let mut i = start + 2;
    while i + 1 < bytes.len() {
        if bytes.get(i..i + 2) == Some(b"/*") {
            // Fail closed on nested block comments to prevent dialect differentials
            // between GenericDialect/PostgreSQL (nested) and MySQL/SQLite/H2 (flat).
            return None;
        }
        if bytes.get(i..i + 2) == Some(b"*/") {
            return Some(i + 2);
        }
        if on_hash_line && matches!(bytes.get(i), Some(b'\n' | b'\r')) {
            return None;
        }
        i += 1;
    }
    None
}

#[cfg(feature = "sql-parse")]
fn slice_has_line_break(bytes: &[u8], start: usize, end: usize) -> bool {
    bytes
        .get(start..end)
        .is_some_and(|slice| slice.contains(&b'\n') || slice.contains(&b'\r'))
}

#[cfg(feature = "sql-parse")]
fn scan_checked_quoted(
    bytes: &[u8],
    start: usize,
    quote: u8,
    opts: QuotedScanOptions,
) -> Option<usize> {
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        if b == b'\\' && (opts.backslash_escape || opts.reject_backslash_quote) {
            let next = *bytes.get(i + 1)?;
            if opts.reject_backslash_quote && next == quote {
                return None;
            }
            if opts.backslash_escape || next == b'\\' {
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if b == quote {
            if bytes.get(i + 1) == Some(&quote) {
                if opts.reject_doubled_quote {
                    return None;
                }
                i += 2;
                continue;
            }
            return Some(i + 1);
        }
        i += 1;
    }
    None
}

#[cfg(feature = "sql-parse")]
fn scan_checked_dollar_quoted(
    bytes: &[u8],
    start: usize,
    tag_end: usize,
    on_hash_line: bool,
) -> Option<usize> {
    let tag = bytes.get(start..tag_end)?;
    let tag_len = tag.len();
    let mut pos = tag_end;
    while pos + tag_len <= bytes.len() {
        if bytes.get(pos..pos + tag_len) == Some(tag) {
            if on_hash_line && slice_has_line_break(bytes, start, pos + tag_len) {
                return None;
            }
            return Some(pos + tag_len);
        }
        pos += 1;
    }
    None
}

#[cfg(feature = "sql-parse")]
const FORBIDDEN_SHOW_VARIABLE_KEYWORDS: &[&str] = &[
    "SELECT",
    "FROM",
    "WHERE",
    "WITH",
    "INTO",
    "VALUES",
    "FOR",
    "JOIN",
    "UNION",
    "EXCEPT",
    "INTERSECT",
    "TABLE",
    "TABLES",
    "VIEW",
    "VIEWS",
    "FUNCTION",
    "FUNCTIONS",
    "PROCEDURE",
    "PROCEDURES",
    "TRIGGER",
    "TRIGGERS",
    "EVENT",
    "EVENTS",
    "OPEN",
    "STATUS",
    "CREATE",
    "DROP",
    "INSERT",
    "UPDATE",
    "DELETE",
    "ALTER",
    "SET",
    "EXECUTE",
    "CALL",
    "COPY",
    "DESCRIBE",
    "EXPLAIN",
    "SUMMARIZE",
    "PIVOT",
    "UNPIVOT",
    "LIKE",
    "ILIKE",
    "IN",
    "ON",
    "USING",
    "HAVING",
    "ORDER",
    "GROUP",
    "LIMIT",
    "OFFSET",
    "QUALIFY",
    "WINDOW",
    "FETCH",
    "RETURNING",
    "ATTACH",
    "DETACH",
    "PRAGMA",
    "MERGE",
    "REPLACE",
    "TRUNCATE",
    "GRANT",
    "REVOKE",
    "LOAD",
    "INSTALL",
    "EXPORT",
    "IMPORT",
    "TERSE",
    "EXTENDED",
    "FULL",
    "EXTERNAL",
];

#[cfg(feature = "sql-parse")]
fn tokenize_statements(dialect: &dyn Dialect, sql: &str) -> Option<Vec<Vec<Token>>> {
    let raw_tokens = Tokenizer::new(dialect, sql).tokenize().ok()?;
    let mut statements = Vec::new();
    let mut current = Vec::new();
    for token in raw_tokens {
        match token {
            Token::Whitespace(_) | Token::EOF => {}
            Token::SemiColon => {
                if !current.is_empty() {
                    statements.push(std::mem::take(&mut current));
                }
            }
            other => current.push(other),
        }
    }
    if !current.is_empty() {
        statements.push(current);
    }
    Some(statements)
}

#[cfg(feature = "sql-parse")]
fn is_valid_show_variable_tokens(tokens: &[Token]) -> bool {
    let Some((Token::Word(first), rest)) = tokens.split_first() else {
        return false;
    };
    if first.quote_style.is_some() || !first.value.eq_ignore_ascii_case("SHOW") || rest.is_empty() {
        return false;
    }
    let mut expect_word = true;
    let mut last_was_period = false;
    for token in rest {
        match token {
            Token::Word(word) => {
                if word.quote_style.is_some()
                    || FORBIDDEN_SHOW_VARIABLE_KEYWORDS
                        .iter()
                        .any(|kw| kw.eq_ignore_ascii_case(&word.value))
                {
                    return false;
                }
                expect_word = false;
                last_was_period = false;
            }
            Token::Period if !expect_word => {
                expect_word = true;
                last_was_period = true;
            }
            _ => return false,
        }
    }
    !last_was_period
}

#[cfg(feature = "sql-parse")]
fn are_pipe_drop_segments_valid(tokens: &[Token]) -> bool {
    let mut i = 0;
    while i < tokens.len() {
        if matches!(tokens.get(i), Some(Token::VerticalBarRightAngleBracket))
            && matches!(
                tokens.get(i + 1),
                Some(Token::Word(w)) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("DROP")
            )
        {
            let start = i + 2;
            let mut end = start;
            while end < tokens.len()
                && !matches!(tokens.get(end), Some(Token::VerticalBarRightAngleBracket))
            {
                end += 1;
            }
            let Some(segment) = tokens.get(start..end) else {
                return false;
            };
            if segment.is_empty() || segment.len().is_multiple_of(2) {
                return false;
            }
            for (idx, tok) in segment.iter().enumerate() {
                if idx.is_multiple_of(2) {
                    if !matches!(tok, Token::Word(w) if w.quote_style != Some('\'')) {
                        return false;
                    }
                } else if !matches!(tok, Token::Comma) {
                    return false;
                }
            }
            i = end;
            continue;
        }
        i += 1;
    }
    true
}

/// Returns `true` if `sql` parses cleanly under `dialect` and every statement is read-only.
///
/// Rejects DML, DDL, data-modifying CTEs, `SELECT ... INTO`, locking clauses, `COPY`, `ATTACH`,
/// `PRAGMA` assignments, multi-statement writes, MySQL/MariaDB executable comments (`/*!...*/`,
/// `/*M!...*/`), nested block comments, known mutating administrative SQL functions, and
/// unparseable SQL.
///
/// Note that client-side SQL analysis cannot inspect arbitrary user-defined functions with side
/// effects; combine `--read-only` with database-level read-only roles or sessions when executing
/// untrusted queries.
#[cfg(feature = "sql-parse")]
#[must_use]
pub fn is_read_only_sql(dialect: &dyn Dialect, sql: &str) -> bool {
    if !is_read_only_lexically_safe(dialect, sql) {
        return false;
    }
    let Ok(statements) = Parser::parse_sql(dialect, sql) else {
        return false;
    };
    if statements.is_empty() {
        return false;
    }
    let has_show_variable = statements
        .iter()
        .any(|stmt| matches!(stmt, SqlStatement::ShowVariable { .. }));
    let has_pipe = sql.contains("|>");
    if has_show_variable || has_pipe {
        let Some(stmt_tokens) = tokenize_statements(dialect, sql) else {
            return false;
        };
        if stmt_tokens.len() != statements.len() {
            return false;
        }
        return statements.iter().zip(&stmt_tokens).all(|(stmt, tokens)| {
            (!has_pipe || are_pipe_drop_segments_valid(tokens))
                && is_read_only_statement(stmt, Some(tokens.as_slice()))
        });
    }
    statements
        .iter()
        .all(|stmt| is_read_only_statement(stmt, None))
}

#[cfg(feature = "sql-parse")]
fn is_read_only_object_name(name: &ObjectName) -> bool {
    name.0.iter().all(|part| match part {
        // Reject single-quoted identifiers (e.g. DuckDB replacement scans `FROM '/etc/passwd'`).
        ObjectNamePart::Identifier(ident) => ident.quote_style != Some('\''),
        ObjectNamePart::Function(func) => {
            !is_mutating_admin_function_name(&func.name.value)
                && func.args.iter().all(is_read_only_function_arg)
        }
    })
}

#[cfg(feature = "sql-parse")]
fn is_read_only_show_filter(filter: &ShowStatementFilter) -> bool {
    match filter {
        ShowStatementFilter::Where(expr) => is_read_only_expr(expr),
        ShowStatementFilter::Like(_)
        | ShowStatementFilter::ILike(_)
        | ShowStatementFilter::NoKeyword(_) => true,
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_show_options(options: &ShowStatementOptions) -> bool {
    let show_in_ok = options
        .show_in
        .as_ref()
        .and_then(|s| s.parent_name.as_ref())
        .is_none_or(is_read_only_object_name);
    let limit_ok = options.limit.as_ref().is_none_or(is_read_only_expr);
    let filter_ok = match &options.filter_position {
        Some(
            ShowStatementFilterPosition::Infix(filter)
            | ShowStatementFilterPosition::Suffix(filter),
        ) => is_read_only_show_filter(filter),
        None => true,
    };
    show_in_ok && limit_ok && filter_ok
}

#[cfg(feature = "sql-parse")]
fn is_inspection_pragma_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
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
            | "integrity_check"
            | "quick_check"
            | "foreign_key_check"
    )
}

#[cfg(feature = "sql-parse")]
fn is_read_only_pragma(name: &ObjectName, has_value: bool, is_eq: bool) -> bool {
    if is_eq || !is_read_only_object_name(name) {
        return false;
    }
    let pragma_name = name
        .0
        .last()
        .map_or_else(String::new, ToString::to_string)
        .to_ascii_lowercase();
    if is_inspection_pragma_name(&pragma_name) {
        return true;
    }
    if !has_value {
        return matches!(
            pragma_name.as_str(),
            "encoding"
                | "foreign_keys"
                | "journal_mode"
                | "synchronous"
                | "user_version"
                | "schema_version"
                | "application_id"
                | "page_size"
                | "page_count"
                | "freelist_count"
                | "show_tables"
                | "show_tables_expanded"
                | "database_size"
                | "version"
                | "platform"
                | "storage_info"
                | "metadata_info"
                | "functions"
                | "extensions"
        );
    }
    false
}

#[cfg(feature = "sql-parse")]
fn is_read_only_statement(statement: &SqlStatement, stmt_tokens: Option<&[Token]>) -> bool {
    match statement {
        SqlStatement::Query(query) => is_read_only_query(query),
        SqlStatement::Explain {
            statement, options, ..
        } => {
            is_read_only_statement(statement, None)
                && options.as_ref().is_none_or(|opts| {
                    opts.iter()
                        .all(|opt| opt.arg.as_ref().is_none_or(is_read_only_expr))
                })
        }
        SqlStatement::ExplainTable { table_name, .. } => is_read_only_object_name(table_name),
        SqlStatement::ShowTables { show_options, .. }
        | SqlStatement::ShowColumns { show_options, .. }
        | SqlStatement::ShowDatabases { show_options, .. }
        | SqlStatement::ShowSchemas { show_options, .. }
        | SqlStatement::ShowViews { show_options, .. } => is_read_only_show_options(show_options),
        SqlStatement::ShowCreate { obj_name, .. } => is_read_only_object_name(obj_name),
        SqlStatement::ShowFunctions { filter }
        | SqlStatement::ShowVariables { filter, .. }
        | SqlStatement::ShowStatus { filter, .. }
        | SqlStatement::ShowCollation { filter } => {
            filter.as_ref().is_none_or(is_read_only_show_filter)
        }
        SqlStatement::ShowVariable { variable } => {
            !variable.is_empty() && stmt_tokens.is_some_and(is_valid_show_variable_tokens)
        }
        SqlStatement::Pragma { name, value, is_eq } => {
            is_read_only_pragma(name, value.is_some(), *is_eq)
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
        && !with.cte_tables.iter().all(|cte| {
            is_read_only_table_alias(&cte.alias, false) && is_read_only_query(&cte.query)
        })
    {
        return false;
    }
    if !is_read_only_set_expr(&query.body) {
        return false;
    }
    if let Some(order_by) = &query.order_by {
        if let OrderByKind::Expressions(exprs) = &order_by.kind
            && !exprs.iter().all(is_read_only_order_by_expr)
        {
            return false;
        }
        if let Some(interpolate) = &order_by.interpolate
            && let Some(exprs) = &interpolate.exprs
            && !exprs
                .iter()
                .all(|item| item.expr.as_ref().is_none_or(is_read_only_expr))
        {
            return false;
        }
    }
    if let Some(limit) = &query.limit_clause {
        let limit_ok = match limit {
            LimitClause::LimitOffset {
                limit,
                offset,
                limit_by,
            } => {
                limit.as_ref().is_none_or(is_read_only_expr)
                    && offset.as_ref().is_none_or(|o| is_read_only_expr(&o.value))
                    && limit_by.iter().all(is_read_only_expr)
            }
            LimitClause::OffsetCommaLimit { offset, limit } => {
                is_read_only_expr(offset) && is_read_only_expr(limit)
            }
        };
        if !limit_ok {
            return false;
        }
    }
    if let Some(fetch) = &query.fetch
        && !fetch.quantity.as_ref().is_none_or(is_read_only_expr)
    {
        return false;
    }
    if let Some(settings) = &query.settings
        && !settings.iter().all(|s| is_read_only_expr(&s.value))
    {
        return false;
    }
    query.pipe_operators.iter().all(is_read_only_pipe_operator)
}

#[cfg(feature = "sql-parse")]
fn is_read_only_set_expr(expr: &SetExpr) -> bool {
    match expr {
        SetExpr::Select(select) => is_read_only_select(select),
        SetExpr::Query(query) => is_read_only_query(query),
        SetExpr::SetOperation { left, right, .. } => {
            is_read_only_set_expr(left) && is_read_only_set_expr(right)
        }
        SetExpr::Values(values) => values
            .rows
            .iter()
            .all(|row| row.iter().all(is_read_only_expr)),
        SetExpr::Table(table) => {
            table
                .table_name
                .as_ref()
                .is_none_or(|ident| ident.quote_style != Some('\''))
                && table
                    .schema_name
                    .as_ref()
                    .is_none_or(|ident| ident.quote_style != Some('\''))
        }
        SetExpr::Insert(_) | SetExpr::Update(_) | SetExpr::Delete(_) | SetExpr::Merge(_) => false,
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_group_by_modifier(modifier: &GroupByWithModifier) -> bool {
    match modifier {
        GroupByWithModifier::GroupingSets(expr) => is_read_only_expr(expr),
        GroupByWithModifier::Rollup | GroupByWithModifier::Cube | GroupByWithModifier::Totals => {
            true
        }
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_select(select: &Select) -> bool {
    if select.into.is_some() {
        return false;
    }
    if let Some(Distinct::On(exprs)) = &select.distinct
        && !exprs.iter().all(is_read_only_expr)
    {
        return false;
    }
    if let Some(top) = &select.top
        && let Some(TopQuantity::Expr(expr)) = &top.quantity
        && !is_read_only_expr(expr)
    {
        return false;
    }
    if !select.projection.iter().all(is_read_only_select_item) {
        return false;
    }
    if !select.from.iter().all(is_read_only_table_with_joins) {
        return false;
    }
    if !select.lateral_views.iter().all(|lv| {
        is_read_only_expr(&lv.lateral_view) && is_read_only_object_name(&lv.lateral_view_name)
    }) {
        return false;
    }
    if !select.prewhere.as_ref().is_none_or(is_read_only_expr)
        || !select.selection.as_ref().is_none_or(is_read_only_expr)
        || !select.having.as_ref().is_none_or(is_read_only_expr)
        || !select.qualify.as_ref().is_none_or(is_read_only_expr)
    {
        return false;
    }
    if !select.connect_by.iter().all(|cb| match cb {
        ConnectByKind::ConnectBy { relationships, .. } => {
            relationships.iter().all(is_read_only_expr)
        }
        ConnectByKind::StartWith { condition, .. } => is_read_only_expr(condition),
    }) {
        return false;
    }
    match &select.group_by {
        GroupByExpr::All(modifiers) => {
            if !modifiers.iter().all(is_read_only_group_by_modifier) {
                return false;
            }
        }
        GroupByExpr::Expressions(exprs, modifiers) => {
            if !exprs.iter().all(is_read_only_expr)
                || !modifiers.iter().all(is_read_only_group_by_modifier)
            {
                return false;
            }
        }
    }
    if !select.named_window.iter().all(|nw| match &nw.1 {
        NamedWindowExpr::NamedWindow(_) => true,
        NamedWindowExpr::WindowSpec(spec) => is_read_only_window_spec(spec),
    }) {
        return false;
    }
    select.cluster_by.iter().all(is_read_only_expr)
        && select.distribute_by.iter().all(is_read_only_expr)
        && select.sort_by.iter().all(is_read_only_order_by_expr)
}

#[cfg(feature = "sql-parse")]
fn is_read_only_wildcard_options(options: &WildcardAdditionalOptions) -> bool {
    options.opt_replace.as_ref().is_none_or(|replace| {
        replace
            .items
            .iter()
            .all(|item| is_read_only_expr(&item.expr))
    })
}

#[cfg(feature = "sql-parse")]
fn is_read_only_select_item(item: &SelectItem) -> bool {
    match item {
        SelectItem::UnnamedExpr(expr)
        | SelectItem::ExprWithAlias { expr, .. }
        | SelectItem::ExprWithAliases { expr, .. } => is_read_only_expr(expr),
        SelectItem::QualifiedWildcard(kind, options) => {
            let kind_ok = match kind {
                SelectItemQualifiedWildcardKind::ObjectName(name) => is_read_only_object_name(name),
                SelectItemQualifiedWildcardKind::Expr(expr) => is_read_only_expr(expr),
            };
            kind_ok && is_read_only_wildcard_options(options)
        }
        SelectItem::Wildcard(options) => is_read_only_wildcard_options(options),
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_order_by_expr(order: &OrderByExpr) -> bool {
    is_read_only_expr(&order.expr)
        && order.with_fill.as_ref().is_none_or(|fill| {
            fill.from.as_ref().is_none_or(is_read_only_expr)
                && fill.to.as_ref().is_none_or(is_read_only_expr)
                && fill.step.as_ref().is_none_or(is_read_only_expr)
        })
}

#[cfg(feature = "sql-parse")]
fn is_read_only_window_frame_bound(bound: &WindowFrameBound) -> bool {
    match bound {
        WindowFrameBound::CurrentRow => true,
        WindowFrameBound::Preceding(expr) | WindowFrameBound::Following(expr) => {
            expr.as_ref().is_none_or(|e| is_read_only_expr(e))
        }
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_window_frame(frame: &WindowFrame) -> bool {
    is_read_only_window_frame_bound(&frame.start_bound)
        && frame
            .end_bound
            .as_ref()
            .is_none_or(is_read_only_window_frame_bound)
}

#[cfg(feature = "sql-parse")]
fn is_read_only_window_spec(spec: &WindowSpec) -> bool {
    spec.partition_by.iter().all(is_read_only_expr)
        && spec.order_by.iter().all(is_read_only_order_by_expr)
        && spec
            .window_frame
            .as_ref()
            .is_none_or(is_read_only_window_frame)
}

#[cfg(feature = "sql-parse")]
fn is_read_only_json_path(path: &JsonPath) -> bool {
    path.path.iter().all(|elem| match elem {
        JsonPathElem::Dot { .. } => true,
        JsonPathElem::Bracket { key } | JsonPathElem::ColonBracket { key } => {
            is_read_only_expr(key)
        }
    })
}

#[cfg(feature = "sql-parse")]
fn is_read_only_table_sample(sample: &TableSample) -> bool {
    sample
        .quantity
        .as_ref()
        .is_none_or(|q| is_read_only_expr(&q.value))
        && sample
            .bucket
            .as_ref()
            .is_none_or(|b| b.on.as_ref().is_none_or(is_read_only_expr))
        && sample.offset.as_ref().is_none_or(is_read_only_expr)
}

#[cfg(feature = "sql-parse")]
fn is_read_only_table_sample_kind(kind: &TableSampleKind) -> bool {
    match kind {
        TableSampleKind::BeforeTableAlias(sample) | TableSampleKind::AfterTableAlias(sample) => {
            is_read_only_table_sample(sample)
        }
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_table_version(version: &TableVersion) -> bool {
    match version {
        TableVersion::ForSystemTimeAsOf(expr)
        | TableVersion::TimestampAsOf(expr)
        | TableVersion::VersionAsOf(expr)
        | TableVersion::Function(expr) => is_read_only_expr(expr),
        TableVersion::Changes { changes, at, end } => {
            is_read_only_expr(changes)
                && is_read_only_expr(at)
                && end.as_ref().is_none_or(is_read_only_expr)
        }
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_table_with_joins(twj: &TableWithJoins) -> bool {
    is_read_only_table_factor(&twj.relation) && twj.joins.iter().all(is_read_only_join)
}

#[cfg(feature = "sql-parse")]
fn is_read_only_join(join: &Join) -> bool {
    if !is_read_only_table_factor(&join.relation) {
        return false;
    }
    let constraint = match &join.join_operator {
        JoinOperator::Join(c)
        | JoinOperator::Inner(c)
        | JoinOperator::Left(c)
        | JoinOperator::LeftOuter(c)
        | JoinOperator::Right(c)
        | JoinOperator::RightOuter(c)
        | JoinOperator::FullOuter(c)
        | JoinOperator::CrossJoin(c)
        | JoinOperator::Semi(c)
        | JoinOperator::LeftSemi(c)
        | JoinOperator::RightSemi(c)
        | JoinOperator::Anti(c)
        | JoinOperator::LeftAnti(c)
        | JoinOperator::RightAnti(c)
        | JoinOperator::StraightJoin(c) => Some(c),
        JoinOperator::AsOf {
            match_condition,
            constraint,
        } => {
            if !is_read_only_expr(match_condition) {
                return false;
            }
            Some(constraint)
        }
        JoinOperator::CrossApply
        | JoinOperator::OuterApply
        | JoinOperator::ArrayJoin
        | JoinOperator::LeftArrayJoin
        | JoinOperator::InnerArrayJoin => None,
    };
    match constraint {
        Some(JoinConstraint::On(expr)) => is_read_only_expr(expr),
        Some(JoinConstraint::Using(names) | JoinConstraint::UsingAlias(names, _)) => {
            names.iter().all(is_read_only_object_name)
        }
        Some(JoinConstraint::Natural | JoinConstraint::None) | None => true,
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_pivot_source(source: &PivotValueSource) -> bool {
    match source {
        PivotValueSource::List(exprs) => exprs.iter().all(|e| is_read_only_expr(&e.expr)),
        PivotValueSource::Any(order_by) => order_by.iter().all(is_read_only_order_by_expr),
        PivotValueSource::Subquery(query) => is_read_only_query(query),
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_xml_table(
    namespaces: &[XmlNamespaceDefinition],
    row_expression: &Expr,
    passing: &XmlPassingClause,
    columns: &[XmlTableColumn],
) -> bool {
    namespaces.iter().all(|ns| is_read_only_expr(&ns.uri))
        && is_read_only_expr(row_expression)
        && passing
            .arguments
            .iter()
            .all(|arg| is_read_only_expr(&arg.expr))
        && columns.iter().all(|col| match &col.option {
            XmlTableColumnOption::NamedInfo {
                r#type,
                path,
                default,
                ..
            } => {
                is_read_only_data_type(r#type)
                    && path.as_ref().is_none_or(is_read_only_expr)
                    && default.as_ref().is_none_or(is_read_only_expr)
            }
            XmlTableColumnOption::ForOrdinality => true,
        })
}

#[cfg(feature = "sql-parse")]
fn is_read_only_semantic_view(
    name: &ObjectName,
    dimensions: &[Expr],
    metrics: &[Expr],
    facts: &[Expr],
    where_clause: Option<&Expr>,
) -> bool {
    is_read_only_object_name(name)
        && dimensions.iter().all(is_read_only_expr)
        && metrics.iter().all(is_read_only_expr)
        && facts.iter().all(is_read_only_expr)
        && where_clause.is_none_or(is_read_only_expr)
}

#[cfg(feature = "sql-parse")]
fn is_locking_table_hint_ident(ident: &Ident) -> bool {
    ident.quote_style.is_none()
        && matches!(
            ident.value.to_ascii_uppercase().as_str(),
            "XLOCK"
                | "UPDLOCK"
                | "TABLOCKX"
                | "TABLOCK"
                | "HOLDLOCK"
                | "PAGLOCK"
                | "ROWLOCK"
                | "SERIALIZABLE"
                | "REPEATABLEREAD"
                | "READCOMMITTEDLOCK"
        )
}

#[cfg(feature = "sql-parse")]
fn is_locking_table_hint_arg(arg: &FunctionArg) -> bool {
    let FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Identifier(ident))) = arg else {
        return false;
    };
    is_locking_table_hint_ident(ident)
}

#[cfg(feature = "sql-parse")]
fn is_read_only_sql_option(opt: &SqlOption) -> bool {
    match opt {
        SqlOption::Ident(name) => is_read_only_object_name(name),
        SqlOption::KeyValue { key, value } => {
            is_read_only_object_name(key) && is_read_only_expr(value)
        }
        SqlOption::Partition { for_values, .. } => for_values.iter().all(is_read_only_expr),
        SqlOption::Clustered(_)
        | SqlOption::Comment(_)
        | SqlOption::TableSpace(_)
        | SqlOption::NamedParenthesizedList(_) => true,
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_sequence_option(opt: &SequenceOptions) -> bool {
    match opt {
        SequenceOptions::DataType(ty) => is_read_only_data_type(ty),
        SequenceOptions::IncrementBy(expr, _)
        | SequenceOptions::StartWith(expr, _)
        | SequenceOptions::Cache(expr) => is_read_only_expr(expr),
        SequenceOptions::MinValue(expr) | SequenceOptions::MaxValue(expr) => {
            expr.as_ref().is_none_or(is_read_only_expr)
        }
        SequenceOptions::OwnedBy(name) => name.as_ref().is_none_or(is_read_only_object_name),
        SequenceOptions::Cycle(_) => true,
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_column_option(option: &ColumnOption) -> bool {
    match option {
        ColumnOption::Default(expr)
        | ColumnOption::Materialized(expr)
        | ColumnOption::Alias(expr)
        | ColumnOption::OnUpdate(expr) => is_read_only_expr(expr),
        ColumnOption::Ephemeral(expr) => expr.as_ref().is_none_or(is_read_only_expr),
        ColumnOption::Srid(expr) => is_read_only_expr(expr),
        ColumnOption::Check(check) => is_read_only_expr(&check.expr),
        ColumnOption::ForeignKey(fk) => is_read_only_object_name(&fk.foreign_table),
        ColumnOption::CharacterSet(name) | ColumnOption::Collation(name) => {
            is_read_only_object_name(name)
        }
        ColumnOption::Generated {
            sequence_options,
            generation_expr,
            ..
        } => {
            generation_expr.as_ref().is_none_or(is_read_only_expr)
                && sequence_options
                    .as_ref()
                    .is_none_or(|opts| opts.iter().all(is_read_only_sequence_option))
        }
        ColumnOption::Options(opts) => opts.iter().all(is_read_only_sql_option),
        ColumnOption::Identity(
            IdentityPropertyKind::Identity(prop) | IdentityPropertyKind::Autoincrement(prop),
        ) => prop.parameters.as_ref().is_none_or(|params| match params {
            IdentityPropertyFormatKind::FunctionCall(p)
            | IdentityPropertyFormatKind::StartAndIncrement(p) => {
                is_read_only_expr(&p.seed) && is_read_only_expr(&p.increment)
            }
        }),
        ColumnOption::Policy(
            ColumnPolicy::MaskingPolicy(prop) | ColumnPolicy::ProjectionPolicy(prop),
        ) => is_read_only_object_name(&prop.policy_name),
        ColumnOption::Tags(tags) => tags
            .tags
            .iter()
            .all(|tag| is_read_only_object_name(&tag.key)),
        ColumnOption::DialectSpecific(_) => false,
        ColumnOption::Null
        | ColumnOption::NotNull
        | ColumnOption::PrimaryKey(_)
        | ColumnOption::Unique(_)
        | ColumnOption::Comment(_)
        | ColumnOption::GenericOptions(_)
        | ColumnOption::OnConflict(_)
        | ColumnOption::Invisible => true,
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_column_def(col: &ColumnDef) -> bool {
    is_read_only_data_type(&col.data_type)
        && col
            .options
            .iter()
            .all(|opt| is_read_only_column_option(&opt.option))
}

#[cfg(feature = "sql-parse")]
fn is_read_only_struct_field(field: &StructField) -> bool {
    is_read_only_data_type(&field.field_type)
        && field
            .options
            .as_ref()
            .is_none_or(|opts| opts.iter().all(is_read_only_sql_option))
}

#[cfg(feature = "sql-parse")]
fn is_read_only_data_type(ty: &SqlDataType) -> bool {
    match ty {
        SqlDataType::Custom(name, _) => is_read_only_object_name(name),
        SqlDataType::Collate(inner, collation) => {
            is_read_only_data_type(inner) && is_read_only_object_name(collation)
        }
        SqlDataType::NamedTable { name, columns } => {
            is_read_only_object_name(name) && columns.iter().all(is_read_only_column_def)
        }
        SqlDataType::Table(columns) => columns
            .as_ref()
            .is_none_or(|cols| cols.iter().all(is_read_only_column_def)),
        SqlDataType::Nested(columns) | SqlDataType::Object(columns) => {
            columns.iter().all(is_read_only_column_def)
        }
        SqlDataType::Struct(fields, _) | SqlDataType::Tuple(fields) => {
            fields.iter().all(is_read_only_struct_field)
        }
        SqlDataType::Union(fields) => fields
            .iter()
            .all(|field| is_read_only_data_type(&field.field_type)),
        SqlDataType::Array(elem) => match elem {
            ArrayElemTypeDef::None => true,
            ArrayElemTypeDef::AngleBracket(inner)
            | ArrayElemTypeDef::SquareBracket(inner, _)
            | ArrayElemTypeDef::Parenthesis(inner)
            | ArrayElemTypeDef::ParenthesisNotNull(inner)
            | ArrayElemTypeDef::Qualified(inner, _) => is_read_only_data_type(inner),
        },
        SqlDataType::Map(key_ty, val_ty, _) => {
            is_read_only_data_type(key_ty) && is_read_only_data_type(val_ty)
        }
        SqlDataType::Nullable(inner) | SqlDataType::LowCardinality(inner) => {
            is_read_only_data_type(inner)
        }
        SqlDataType::Enum(members, _) => members.iter().all(|member| match member {
            EnumMember::Name(_) => true,
            EnumMember::NamedValue(_, expr) => is_read_only_expr(expr),
        }),
        _ => true,
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_json_table_column(col: &JsonTableColumn) -> bool {
    match col {
        JsonTableColumn::Named(named) => is_read_only_data_type(&named.r#type),
        JsonTableColumn::ForOrdinality(_) => true,
        JsonTableColumn::Nested(nested) => {
            nested.columns.iter().all(is_read_only_json_table_column)
        }
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_table_alias(alias: &TableAlias, check_locking_hints: bool) -> bool {
    alias.columns.iter().all(|col| {
        if !col.data_type.as_ref().is_none_or(is_read_only_data_type) {
            return false;
        }
        if !check_locking_hints {
            return true;
        }
        !is_locking_table_hint_ident(&col.name)
            && !matches!(
                &col.data_type,
                Some(SqlDataType::Custom(obj_name, _))
                    if obj_name.0.iter().any(|part| matches!(
                        part,
                        ObjectNamePart::Identifier(ident) if is_locking_table_hint_ident(ident)
                    ))
            )
    })
}

#[cfg(feature = "sql-parse")]
fn is_read_only_table_args(name: &ObjectName, args: &TableFunctionArgs) -> bool {
    !is_mutating_admin_function(name)
        && args
            .args
            .iter()
            .all(|arg| !is_locking_table_hint_arg(arg) && is_read_only_function_arg(arg))
        && args
            .settings
            .as_ref()
            .is_none_or(|s| s.iter().all(|setting| is_read_only_expr(&setting.value)))
}

#[cfg(feature = "sql-parse")]
fn is_read_only_pivot(
    table: &TableFactor,
    aggregate_functions: &[ExprWithAlias],
    value_column: &[Expr],
    value_source: &PivotValueSource,
    default_on_null: Option<&Expr>,
) -> bool {
    is_read_only_table_factor(table)
        && aggregate_functions
            .iter()
            .all(|e| is_read_only_expr(&e.expr))
        && value_column.iter().all(is_read_only_expr)
        && is_read_only_pivot_source(value_source)
        && default_on_null.is_none_or(is_read_only_expr)
}

#[cfg(feature = "sql-parse")]
fn is_read_only_table_hint(hint: &Expr) -> bool {
    let Expr::Identifier(ident) = hint else {
        return false;
    };
    ident.quote_style.is_none()
        && matches!(
            ident.value.to_ascii_uppercase().as_str(),
            "NOLOCK" | "READUNCOMMITTED" | "READCOMMITTED" | "READPAST" | "NOEXPAND"
        )
}

#[cfg(feature = "sql-parse")]
const fn table_factor_alias(factor: &TableFactor) -> Option<&TableAlias> {
    match factor {
        TableFactor::Table { alias, .. }
        | TableFactor::Derived { alias, .. }
        | TableFactor::TableFunction { alias, .. }
        | TableFactor::Function { alias, .. }
        | TableFactor::UNNEST { alias, .. }
        | TableFactor::JsonTable { alias, .. }
        | TableFactor::OpenJsonTable { alias, .. }
        | TableFactor::NestedJoin { alias, .. }
        | TableFactor::Pivot { alias, .. }
        | TableFactor::Unpivot { alias, .. }
        | TableFactor::MatchRecognize { alias, .. }
        | TableFactor::XmlTable { alias, .. }
        | TableFactor::SemanticView { alias, .. } => alias.as_ref(),
        TableFactor::UnpivotExpr { .. } => None,
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_table_relation(
    name: &ObjectName,
    args: Option<&TableFunctionArgs>,
    with_hints: &[Expr],
    version: Option<&TableVersion>,
    json_path: Option<&JsonPath>,
    sample: Option<&TableSampleKind>,
) -> bool {
    is_read_only_object_name(name)
        && args.is_none_or(|a| is_read_only_table_args(name, a))
        && with_hints.iter().all(is_read_only_table_hint)
        && version.is_none_or(is_read_only_table_version)
        && json_path.is_none_or(is_read_only_json_path)
        && sample.is_none_or(is_read_only_table_sample_kind)
}

#[cfg(feature = "sql-parse")]
fn is_read_only_unpivot(table: &TableFactor, value: &Expr, columns: &[ExprWithAlias]) -> bool {
    is_read_only_table_factor(table)
        && is_read_only_expr(value)
        && columns.iter().all(|c| is_read_only_expr(&c.expr))
}

#[cfg(feature = "sql-parse")]
fn is_read_only_table_factor(factor: &TableFactor) -> bool {
    let check_locking_hints = matches!(factor, TableFactor::Table { args: None, .. });
    if !table_factor_alias(factor).is_none_or(|a| is_read_only_table_alias(a, check_locking_hints))
    {
        return false;
    }
    match factor {
        TableFactor::Table {
            name,
            args,
            with_hints,
            version,
            json_path,
            sample,
            ..
        } => is_read_only_table_relation(
            name,
            args.as_ref(),
            with_hints,
            version.as_ref(),
            json_path.as_ref(),
            sample.as_ref(),
        ),
        TableFactor::Derived {
            subquery, sample, ..
        } => {
            is_read_only_query(subquery)
                && sample.as_ref().is_none_or(is_read_only_table_sample_kind)
        }
        TableFactor::TableFunction { expr, .. } => is_read_only_expr(expr),
        TableFactor::Function { name, args, .. } => {
            !is_mutating_admin_function(name)
                && is_read_only_object_name(name)
                && args.iter().all(is_read_only_function_arg)
        }
        TableFactor::UNNEST { array_exprs, .. } => array_exprs.iter().all(is_read_only_expr),
        TableFactor::JsonTable {
            json_expr, columns, ..
        } => is_read_only_expr(json_expr) && columns.iter().all(is_read_only_json_table_column),
        TableFactor::OpenJsonTable {
            json_expr, columns, ..
        } => {
            is_read_only_expr(json_expr)
                && columns.iter().all(|c| is_read_only_data_type(&c.r#type))
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => is_read_only_table_with_joins(table_with_joins),
        TableFactor::Pivot {
            table,
            aggregate_functions,
            value_column,
            value_source,
            default_on_null,
            ..
        } => is_read_only_pivot(
            table,
            aggregate_functions,
            value_column,
            value_source,
            default_on_null.as_ref(),
        ),
        TableFactor::Unpivot {
            table,
            value,
            columns,
            ..
        } => is_read_only_unpivot(table, value, columns),
        TableFactor::UnpivotExpr { expression, .. } => is_read_only_expr(expression),
        TableFactor::MatchRecognize {
            table,
            partition_by,
            order_by,
            measures,
            symbols,
            ..
        } => {
            is_read_only_table_factor(table)
                && partition_by.iter().all(is_read_only_expr)
                && order_by.iter().all(is_read_only_order_by_expr)
                && measures.iter().all(|m| is_read_only_expr(&m.expr))
                && symbols.iter().all(|s| is_read_only_expr(&s.definition))
        }
        TableFactor::XmlTable {
            namespaces,
            row_expression,
            passing,
            columns,
            ..
        } => is_read_only_xml_table(namespaces, row_expression, passing, columns),
        TableFactor::SemanticView {
            name,
            dimensions,
            metrics,
            facts,
            where_clause,
            ..
        } => is_read_only_semantic_view(name, dimensions, metrics, facts, where_clause.as_ref()),
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_pipe_operator(op: &PipeOperator) -> bool {
    match op {
        PipeOperator::Limit { expr, offset } => {
            is_read_only_expr(expr) && offset.as_ref().is_none_or(is_read_only_expr)
        }
        PipeOperator::Where { expr } => is_read_only_expr(expr),
        PipeOperator::OrderBy { exprs } => exprs.iter().all(is_read_only_order_by_expr),
        PipeOperator::Select { exprs } | PipeOperator::Extend { exprs } => {
            exprs.iter().all(is_read_only_select_item)
        }
        PipeOperator::Set { assignments } => {
            assignments.iter().all(|a| is_read_only_expr(&a.value))
        }
        PipeOperator::TableSample { sample } => is_read_only_table_sample(sample),
        PipeOperator::Drop { columns } => {
            !columns.is_empty() && columns.iter().all(|c| c.quote_style != Some('\''))
        }
        PipeOperator::As { .. } | PipeOperator::Rename { .. } | PipeOperator::Unpivot { .. } => {
            true
        }
        PipeOperator::Aggregate {
            full_table_exprs,
            group_by_expr,
        } => {
            full_table_exprs
                .iter()
                .all(|e| is_read_only_expr(&e.expr.expr))
                && group_by_expr
                    .iter()
                    .all(|e| is_read_only_expr(&e.expr.expr))
        }
        PipeOperator::Union { queries, .. }
        | PipeOperator::Intersect { queries, .. }
        | PipeOperator::Except { queries, .. } => queries.iter().all(is_read_only_query),
        PipeOperator::Pivot {
            aggregate_functions,
            value_source,
            ..
        } => {
            aggregate_functions
                .iter()
                .all(|e| is_read_only_expr(&e.expr))
                && is_read_only_pivot_source(value_source)
        }
        PipeOperator::Join(join) => is_read_only_join(join),
        PipeOperator::Call { .. } => false,
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_function_arg(arg: &FunctionArg) -> bool {
    let arg_expr = match arg {
        FunctionArg::Named { arg, .. } | FunctionArg::Unnamed(arg) => arg,
        FunctionArg::ExprNamed { name, arg, .. } => {
            if !is_read_only_expr(name) {
                return false;
            }
            arg
        }
    };
    match arg_expr {
        FunctionArgExpr::Expr(expr) => is_read_only_expr(expr),
        FunctionArgExpr::QualifiedWildcard(name) => is_read_only_object_name(name),
        FunctionArgExpr::Wildcard => true,
        FunctionArgExpr::WildcardWithOptions(options) => is_read_only_wildcard_options(options),
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_function_arg_clause(clause: &FunctionArgumentClause) -> bool {
    match clause {
        FunctionArgumentClause::Where(expr) | FunctionArgumentClause::Limit(expr) => {
            is_read_only_expr(expr)
        }
        FunctionArgumentClause::OrderBy(order_by) => {
            order_by.iter().all(is_read_only_order_by_expr)
        }
        FunctionArgumentClause::Having(HavingBound(_, expr)) => is_read_only_expr(expr),
        FunctionArgumentClause::OnOverflow(ListAggOnOverflow::Truncate { filler, .. }) => {
            filler.as_ref().is_none_or(|e| is_read_only_expr(e))
        }
        FunctionArgumentClause::OnOverflow(ListAggOnOverflow::Error)
        | FunctionArgumentClause::IgnoreOrRespectNulls(_)
        | FunctionArgumentClause::Separator(_)
        | FunctionArgumentClause::JsonNullClause(_)
        | FunctionArgumentClause::JsonReturningClause(_) => true,
    }
}

#[cfg(feature = "sql-parse")]
fn is_read_only_function_arguments(arguments: &FunctionArguments) -> bool {
    match arguments {
        FunctionArguments::None => true,
        FunctionArguments::Subquery(query) => is_read_only_query(query),
        FunctionArguments::List(list) => {
            list.args.iter().all(is_read_only_function_arg)
                && list.clauses.iter().all(is_read_only_function_arg_clause)
        }
    }
}

#[cfg(feature = "sql-parse")]
const MUTATING_ADMIN_FUNCTION_PREFIXES: &[&str] = &[
    "dblink",
    "lo_",
    "pg_file_",
    "pg_read_",
    "pg_ls_",
    "pg_stat_reset",
    "pg_create_",
    "pg_drop_",
    "pg_copy_",
    "pg_wal_replay_",
    "pg_xlog_replay_",
    "pg_logical_slot_get_",
    "pg_replication_origin_",
    "pg_advisory_",
    "pg_try_advisory_",
    "cursor_to_xml",
    "system$",
    "read_csv",
    "read_parquet",
    "read_json",
    "read_ndjson",
    "read_xlsx",
    "read_text",
    "read_blob",
    "read_ipc",
    "read_orc",
    "read_avro",
    "read_delta",
    "read_iceberg",
    "parquet_",
    "sqlite_",
    "postgres_",
    "mysql_",
    "executable",
    "cluster",
    "azureblobstorage",
    "iceberg",
    "deltalake",
];

#[cfg(feature = "sql-parse")]
const MUTATING_ADMIN_FUNCTION_NAMES: &[&str] = &[
    "load_extension",
    "set_config",
    "set",
    "abort_session",
    "cancel_session",
    "pg_terminate_backend",
    "pg_cancel_backend",
    "pg_reload_conf",
    "pg_rotate_logfile",
    "pg_switch_wal",
    "pg_switch_xlog",
    "pg_promote",
    "pg_import_system_collations",
    "pg_logical_emit_message",
    "pg_replication_slot_advance",
    "pg_notify",
    "pg_backup_start",
    "pg_backup_stop",
    "pg_start_backup",
    "pg_stop_backup",
    "pg_stat_file",
    "pg_export_snapshot",
    "lowrite",
    "loread",
    "setval",
    "nextval",
    "openrowset",
    "openquery",
    "opendatasource",
    "writefile",
    "readfile",
    "edit",
    "fts3_tokenizer",
    "duckdb_secrets",
    "which_secret",
    "query",
    "query_table",
    "delta_scan",
    "glob",
    "sniff_csv",
    "url",
    "urlcluster",
    "file",
    "filecluster",
    "s3",
    "s3cluster",
    "s3queue",
    "gcs",
    "gcscluster",
    "hdfs",
    "hdfscluster",
    "remote",
    "remotesecure",
    "odbc",
    "jdbc",
    "mysql",
    "postgresql",
    "sqlite",
    "mongodb",
    "redis",
    "hudi",
    "file_write",
    "file_read",
    "csvwrite",
    "csvread",
    "link_schema",
    "script",
    "query_to_xml",
    "query_to_xmlschema",
    "query_to_xml_and_xmlschema",
    "database_to_xml",
    "schema_to_xml",
    "table_to_xml",
    "xp_cmdshell",
    "sp_configure",
    "load_file",
    "get_lock",
];

#[cfg(feature = "sql-parse")]
fn is_mutating_admin_function_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    MUTATING_ADMIN_FUNCTION_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix))
        || MUTATING_ADMIN_FUNCTION_NAMES.contains(&lower.as_str())
}

#[cfg(feature = "sql-parse")]
fn is_mutating_admin_function(name: &ObjectName) -> bool {
    name.0.last().is_some_and(|part| match part {
        ObjectNamePart::Identifier(ident) => is_mutating_admin_function_name(&ident.value),
        ObjectNamePart::Function(func) => is_mutating_admin_function_name(&func.name.value),
    })
}

#[cfg(feature = "sql-parse")]
fn is_read_only_function(func: &Function) -> bool {
    if is_mutating_admin_function(&func.name) || !is_read_only_object_name(&func.name) {
        return false;
    }
    let params_ok = is_read_only_function_arguments(&func.parameters);
    let args_ok = is_read_only_function_arguments(&func.args);
    let filter_ok = func.filter.as_ref().is_none_or(|f| is_read_only_expr(f));
    let over_ok = match &func.over {
        Some(WindowType::WindowSpec(spec)) => is_read_only_window_spec(spec),
        Some(WindowType::NamedWindow(_)) | None => true,
    };
    let within_ok = func.within_group.iter().all(is_read_only_order_by_expr);
    params_ok && args_ok && filter_ok && over_ok && within_ok
}

#[cfg(feature = "sql-parse")]
#[expect(
    clippy::too_many_lines,
    reason = "exhaustive match over sqlparser::ast::Expr variants ensures no nested subquery is missed"
)]
fn is_read_only_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Subquery(query)
        | Expr::Exists {
            subquery: query, ..
        } => is_read_only_query(query),
        Expr::In { expr, target, .. } => {
            is_read_only_expr(expr)
                && match target {
                    InTarget::List(list) => list.iter().all(is_read_only_expr),
                    InTarget::Subquery(query) => is_read_only_query(query),
                    InTarget::Unnest(inner) => is_read_only_expr(inner),
                    InTarget::Table { name, args } => {
                        is_read_only_object_name(name)
                            && args.as_ref().is_none_or(|a| {
                                !is_mutating_admin_function(name)
                                    && a.iter().all(is_read_only_function_arg)
                            })
                    }
                }
        }
        Expr::Function(func) => is_read_only_function(func),
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            operand.as_ref().is_none_or(|e| is_read_only_expr(e))
                && conditions
                    .iter()
                    .all(|cw| is_read_only_expr(&cw.condition) && is_read_only_expr(&cw.result))
                && else_result.as_ref().is_none_or(|e| is_read_only_expr(e))
        }
        Expr::BinaryOp { left, right, .. }
        | Expr::AnyOp { left, right, .. }
        | Expr::AllOp { left, right, .. }
        | Expr::IsDistinctFrom(left, right)
        | Expr::IsNotDistinctFrom(left, right) => {
            is_read_only_expr(left) && is_read_only_expr(right)
        }
        Expr::Between {
            expr, low, high, ..
        } => is_read_only_expr(expr) && is_read_only_expr(low) && is_read_only_expr(high),
        Expr::Like {
            expr,
            pattern,
            escape_char,
            ..
        }
        | Expr::ILike {
            expr,
            pattern,
            escape_char,
            ..
        }
        | Expr::SimilarTo {
            expr,
            pattern,
            escape_char,
            ..
        } => {
            is_read_only_expr(expr)
                && is_read_only_expr(pattern)
                && escape_char.as_ref().is_none_or(|e| is_read_only_expr(e))
        }
        Expr::RLike { expr, pattern, .. } => is_read_only_expr(expr) && is_read_only_expr(pattern),
        Expr::JsonAccess { value, path } => {
            is_read_only_expr(value) && is_read_only_json_path(path)
        }
        Expr::UnaryOp { expr, .. }
        | Expr::IsFalse(expr)
        | Expr::IsNotFalse(expr)
        | Expr::IsTrue(expr)
        | Expr::IsNotTrue(expr)
        | Expr::IsNull(expr)
        | Expr::IsNotNull(expr)
        | Expr::IsUnknown(expr)
        | Expr::IsNotUnknown(expr)
        | Expr::IsJson { expr, .. }
        | Expr::IsNormalized { expr, .. }
        | Expr::Extract { expr, .. }
        | Expr::Ceil { expr, .. }
        | Expr::Floor { expr, .. }
        | Expr::Nested(expr)
        | Expr::Named { expr, .. }
        | Expr::OuterJoin(expr)
        | Expr::Prior(expr)
        | Expr::Prefixed { value: expr, .. } => is_read_only_expr(expr),
        Expr::Cast {
            expr, data_type, ..
        } => is_read_only_expr(expr) && is_read_only_data_type(data_type),
        Expr::Collate { expr, collation } => {
            is_read_only_expr(expr) && is_read_only_object_name(collation)
        }
        Expr::Convert {
            expr,
            data_type,
            charset,
            styles,
            ..
        } => {
            is_read_only_expr(expr)
                && data_type.as_ref().is_none_or(is_read_only_data_type)
                && charset.as_ref().is_none_or(is_read_only_object_name)
                && styles.iter().all(is_read_only_expr)
        }
        Expr::AtTimeZone {
            timestamp,
            time_zone,
        } => is_read_only_expr(timestamp) && is_read_only_expr(time_zone),
        Expr::Position { expr, r#in } => is_read_only_expr(expr) && is_read_only_expr(r#in),
        Expr::Substring {
            expr,
            substring_from,
            substring_for,
            ..
        } => {
            is_read_only_expr(expr)
                && substring_from.as_ref().is_none_or(|e| is_read_only_expr(e))
                && substring_for.as_ref().is_none_or(|e| is_read_only_expr(e))
        }
        Expr::Trim {
            trim_what,
            expr,
            trim_characters,
            ..
        } => {
            is_read_only_expr(expr)
                && trim_what.as_ref().is_none_or(|e| is_read_only_expr(e))
                && trim_characters
                    .as_ref()
                    .is_none_or(|cs| cs.iter().all(is_read_only_expr))
        }
        Expr::Overlay {
            expr,
            overlay_what,
            overlay_from,
            overlay_for,
        } => {
            is_read_only_expr(expr)
                && is_read_only_expr(overlay_what)
                && is_read_only_expr(overlay_from)
                && overlay_for.as_ref().is_none_or(|e| is_read_only_expr(e))
        }
        Expr::CompoundFieldAccess { root, access_chain } => {
            is_read_only_expr(root)
                && access_chain.iter().all(|access| match access {
                    AccessExpr::Dot(e) => is_read_only_expr(e),
                    AccessExpr::Subscript(Subscript::Index { index }) => is_read_only_expr(index),
                    AccessExpr::Subscript(Subscript::Slice {
                        lower_bound,
                        upper_bound,
                        stride,
                    }) => {
                        lower_bound.as_ref().is_none_or(is_read_only_expr)
                            && upper_bound.as_ref().is_none_or(is_read_only_expr)
                            && stride.as_ref().is_none_or(is_read_only_expr)
                    }
                })
        }
        Expr::GroupingSets(sets) | Expr::Cube(sets) | Expr::Rollup(sets) => {
            sets.iter().all(|group| group.iter().all(is_read_only_expr))
        }
        Expr::Tuple(exprs) => exprs.iter().all(is_read_only_expr),
        Expr::Struct { values, fields } => {
            values.iter().all(is_read_only_expr) && fields.iter().all(is_read_only_struct_field)
        }
        Expr::Dictionary(fields) => fields.iter().all(|f| is_read_only_expr(&f.value)),
        Expr::Map(map) => map
            .entries
            .iter()
            .all(|e| is_read_only_expr(&e.key) && is_read_only_expr(&e.value)),
        Expr::Array(arr) => arr.elem.iter().all(is_read_only_expr),
        Expr::Interval(interval) => is_read_only_expr(&interval.value),
        Expr::Lambda(lambda) => is_read_only_expr(&lambda.body),
        Expr::MemberOf(member) => {
            is_read_only_expr(&member.value) && is_read_only_expr(&member.array)
        }
        Expr::MatchAgainst { columns, .. } => columns.iter().all(is_read_only_object_name),
        Expr::QualifiedWildcard(name, _) => is_read_only_object_name(name),
        Expr::TypedString(typed) => is_read_only_data_type(&typed.data_type),
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) | Expr::Value(_) | Expr::Wildcard(_) => {
            true
        }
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
pub fn default_match_statement(statement: &SqlStatement) -> StatementMetadata {
    match statement {
        SqlStatement::CreateSchema { .. }
        | SqlStatement::CreateDatabase { .. }
        | SqlStatement::CreateView { .. }
        | SqlStatement::CreateIndex(_)
        | SqlStatement::CreateTable(_)
        | SqlStatement::CreateSequence { .. }
        | SqlStatement::AlterTable { .. }
        | SqlStatement::AlterIndex { .. }
        | SqlStatement::AlterView { .. }
        | SqlStatement::RenameTable(_)
        | SqlStatement::Drop { .. } => StatementMetadata::DDL,
        SqlStatement::Query(_)
        | SqlStatement::Explain { .. }
        | SqlStatement::ExplainTable { .. }
        | SqlStatement::ShowTables { .. }
        | SqlStatement::ShowColumns { .. }
        | SqlStatement::ShowDatabases { .. }
        | SqlStatement::ShowSchemas { .. }
        | SqlStatement::ShowViews { .. }
        | SqlStatement::ShowCreate { .. }
        | SqlStatement::ShowFunctions { .. }
        | SqlStatement::ShowVariables { .. }
        | SqlStatement::ShowVariable { .. }
        | SqlStatement::ShowStatus { .. }
        | SqlStatement::ShowCollation { .. } => StatementMetadata::Query,
        SqlStatement::Pragma { name, value, is_eq }
            if is_read_only_pragma(name, value.is_some(), *is_eq) =>
        {
            StatementMetadata::Query
        }
        SqlStatement::Insert(_) | SqlStatement::Update { .. } | SqlStatement::Delete(_) => {
            StatementMetadata::DML
        }
        _ => StatementMetadata::Unknown,
    }
}

#[cfg(feature = "sql-parse")]
fn starts_with_keyword(trimmed: &str, keyword: &str) -> bool {
    trimmed.get(..keyword.len()).is_some_and(|prefix| {
        prefix.eq_ignore_ascii_case(keyword)
            && trimmed
                .as_bytes()
                .get(keyword.len())
                .is_none_or(|&b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b'$'))
    })
}

#[cfg(feature = "sql-parse")]
fn has_leading_select_keyword(sql: &str) -> bool {
    let trimmed = sql.trim_start();
    if starts_with_keyword(trimmed, "select")
        || starts_with_keyword(trimmed, "show")
        || starts_with_keyword(trimmed, "explain")
    {
        return true;
    }
    if starts_with_keyword(trimmed, "pragma") {
        let rest = trimmed.get(6..).unwrap_or_default().trim_start();
        let ident_end = rest
            .bytes()
            .position(|b| !(b.is_ascii_alphanumeric() || b == b'_'))
            .unwrap_or(rest.len());
        let name = rest.get(..ident_end).unwrap_or_default();
        let after = rest.get(ident_end..).unwrap_or_default().trim_start();
        if !after.starts_with('=') && is_inspection_pragma_name(name) {
            return true;
        }
    }
    false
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
        let _ = self.connection.execute_refs("COMMIT", &[]).await?;
        self.finished = true;
        Ok(())
    }

    async fn rollback(mut self) -> Result<()> {
        let _ = self.connection.execute_refs("ROLLBACK", &[]).await?;
        self.finished = true;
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
        let _ = self.connection.execute_refs("COMMIT", &[]).await?;
        self.finished = true;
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
        let _ = self.connection.execute_refs("ROLLBACK", &[]).await?;
        self.finished = true;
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
        } else if has_leading_select_keyword(sql) {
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
        } else if has_leading_select_keyword(sql) {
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
        if self.metadata.is_some() && crate::may_invalidate_schema(sql) {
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
        if self.metadata.is_some() && crate::may_invalidate_schema(stmt.sql()) {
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
        assert_eq!(
            convert_to_numbered_placeholders(
                "SELECT ts AT TIME ZONE ? FROM t FETCH NEXT ? ROWS ONLY"
            ),
            "SELECT ts AT TIME ZONE $1 FROM t FETCH NEXT $2 ROWS ONLY"
        );

        // Unreserved PostgreSQL column names before JSONB `?` must NOT be misclassified as placeholders.
        for col in [
            "value", "row", "filter", "first", "next", "at", "zone", "match", "default",
        ] {
            let query = format!("SELECT {col} ? 'k' FROM t WHERE id = ?");
            let expected = format!("SELECT {col} ? 'k' FROM t WHERE id = $1");
            assert_eq!(
                convert_to_numbered_placeholders(&query),
                expected,
                "column {col}"
            );
        }

        // SQL Server `[bracketed]` identifiers (with `]]` escapes) and `$` identifiers must not be corrupted.
        assert_eq!(
            convert_to_at_placeholders("SELECT [is_active?], [a]]?b] FROM t WHERE id = ?"),
            "SELECT [is_active?], [a]]?b] FROM t WHERE id = @P1"
        );
        assert!(matches!(
            convert_to_at_placeholders("SELECT [only?] FROM t"),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            convert_to_at_placeholders("SELECT $a$ FROM t WHERE id = ?"),
            "SELECT $a$ FROM t WHERE id = @P1"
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
        use sqlparser::dialect::{
            BigQueryDialect, DuckDbDialect, PostgreSqlDialect, SQLiteDialect,
        };

        let generic = GenericDialect {};
        let pg = PostgreSqlDialect {};
        let sqlite = SQLiteDialect {};
        let duckdb = DuckDbDialect {};
        let bq = BigQueryDialect {};

        let blocked: [(&dyn Dialect, &str); 31] = [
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
            (&sqlite, "PRAGMA optimize"),
            (&sqlite, "PRAGMA incremental_vacuum"),
            (&sqlite, "PRAGMA wal_checkpoint"),
            (&duckdb, "PRAGMA checkpoint"),
            (&duckdb, "PRAGMA force_checkpoint"),
            (&sqlite, "ATTACH DATABASE 'x.db' AS x"),
            (&pg, "COPY t TO '/tmp/x'"),
            (&generic, "SELECT 1; DROP TABLE t"),
            (&generic, "SELECT 1 UNION (SELECT * FROM t FOR UPDATE)"),
            (&generic, "SELECT (SELECT id FROM t FOR UPDATE)"),
            (
                &generic,
                "SELECT * FROM t WHERE EXISTS (SELECT 1 FROM u FOR UPDATE)",
            ),
            (
                &generic,
                "SELECT a FROM t GROUP BY a HAVING EXISTS (SELECT 1 FROM u FOR UPDATE)",
            ),
            (
                &generic,
                "SELECT * FROM t JOIN u ON EXISTS (SELECT 1 FROM v FOR UPDATE)",
            ),
            (
                &generic,
                "SELECT * FROM t ORDER BY (SELECT 1 FROM u FOR UPDATE)",
            ),
            (&bq, "FROM t |> CALL mutating_tvf()"),
        ];
        for (dialect, sql) in blocked {
            assert!(!is_read_only_sql(dialect, sql), "expected blocked: {sql}");
        }
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_is_read_only_sql_comment_bypasses_and_ast_subtrees() {
        use sqlparser::dialect::{
            BigQueryDialect, ClickHouseDialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect,
            SnowflakeDialect,
        };

        let generic = GenericDialect {};
        let mysql = MySqlDialect {};
        let pg = PostgreSqlDialect {};
        let sqlite = SQLiteDialect {};
        let bq = BigQueryDialect {};
        let ch = ClickHouseDialect {};
        let sf = SnowflakeDialect {};

        // CRIT-1: MariaDB executable comments, MySQL executable comments, and nested block comments
        for dialect in [
            &generic as &dyn Dialect,
            &mysql as &dyn Dialect,
            &pg as &dyn Dialect,
            &sqlite as &dyn Dialect,
        ] {
            for sql in [
                "SELECT 1 /*M! ; DROP TABLE users */",
                "SELECT 1 /*m! ; DROP TABLE users */",
                "SELECT 1 /*M!100000 ; DROP TABLE users */",
                "SELECT 1 /*! ; DROP TABLE users */",
                "SELECT 1 /*!50000 DROP TABLE users */",
                "SELECT 1 /* /* */ ; DROP TABLE users -- */",
                "SELECT 1 /* unterminated",
                "SELECT 'unterminated",
            ] {
                assert!(
                    !is_read_only_sql(dialect, sql),
                    "expected comment/lexical bypass blocked: {sql}"
                );
            }
        }

        // Benign comments and strings containing comment-like text stay allowed
        assert!(is_read_only_sql(
            &generic,
            "SELECT '/*M! ; DROP TABLE users */', '/* /* */' /* benign comment */"
        ));
        assert!(is_read_only_sql(
            &pg,
            "SELECT $$/*M! ; DROP TABLE users */$$"
        ));

        // HIGH-5: Previously unchecked AST subtrees containing locking subqueries
        let subtree_bypasses: [(&dyn Dialect, &str); 13] = [
            (
                &mysql,
                "SHOW TABLES WHERE EXISTS (SELECT 1 FROM u FOR UPDATE)",
            ),
            (
                &mysql,
                "SHOW COLUMNS FROM t WHERE EXISTS (SELECT 1 FROM u FOR UPDATE)",
            ),
            (
                &mysql,
                "SHOW VARIABLES WHERE EXISTS (SELECT 1 FROM u FOR UPDATE)",
            ),
            (
                &pg,
                "SELECT SUM(a) OVER w FROM t WINDOW w AS (PARTITION BY (SELECT id FROM u FOR UPDATE))",
            ),
            (
                &pg,
                "SELECT SUM(a) OVER (ORDER BY a ROWS (SELECT 1 FROM u FOR UPDATE) PRECEDING) FROM t",
            ),
            (
                &bq,
                "SELECT * REPLACE ((SELECT id FROM u FOR UPDATE) AS a) FROM t",
            ),
            (&bq, "SELECT (SELECT id FROM u FOR UPDATE).* FROM t"),
            (
                &bq,
                "SELECT ARRAY_AGG(a ORDER BY (SELECT id FROM u FOR UPDATE)) FROM t",
            ),
            (
                &bq,
                "SELECT COUNT(* WHERE EXISTS (SELECT 1 FROM u FOR UPDATE)) FROM t",
            ),
            (
                &bq,
                "SELECT ARRAY_AGG(a LIMIT (SELECT 1 FROM u FOR UPDATE)) FROM t",
            ),
            (&sf, "SELECT src[(SELECT 'k' FROM u FOR UPDATE)] FROM t"),
            (&sf, "SELECT src:a[(SELECT 0 FROM u FOR UPDATE)] FROM t"),
            (
                &ch,
                "SELECT * FROM t SETTINGS max_threads = (SELECT 1 FROM u FOR UPDATE)",
            ),
        ];
        for (dialect, sql) in subtree_bypasses {
            assert!(
                !is_read_only_sql(dialect, sql),
                "expected AST subtree bypass blocked: {sql}"
            );
        }

        // Known mutating administrative SQL functions are blocked
        assert!(!is_read_only_sql(
            &sqlite,
            "SELECT load_extension('evil.so')"
        ));
        assert!(!is_read_only_sql(&pg, "SELECT pg_terminate_backend(1234)"));
        assert!(!is_read_only_sql(
            &pg,
            "SELECT set_config('search_path', 'evil', false)"
        ));
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_is_read_only_sql_mutating_admin_functions() {
        use sqlparser::ast::{Ident, ObjectNamePartFunction};
        use sqlparser::dialect::{PostgreSqlDialect, SQLiteDialect};

        let generic = GenericDialect {};
        let pg = PostgreSqlDialect {};
        let sqlite = SQLiteDialect {};

        let blocked: [(&dyn Dialect, &str); 10] = [
            (
                &pg,
                "SELECT * FROM set_config('default_transaction_read_only', 'off', false)",
            ),
            (
                &generic,
                "SELECT * FROM set_config('default_transaction_read_only', 'off', false)",
            ),
            (&pg, "SELECT * FROM dblink_exec('conn', 'DROP TABLE users')"),
            (&pg, "SELECT * FROM pg_catalog.pg_terminate_backend(1234)"),
            (
                &pg,
                "SELECT * FROM \"pg_catalog\".\"set_config\"('default_transaction_read_only', 'off', false)",
            ),
            (&pg, "SELECT * FROM lo_export(16384, '/tmp/pwn')"),
            (
                &pg,
                "SELECT * FROM (SELECT 1) t, LATERAL set_config('default_transaction_read_only', 'off', false)",
            ),
            (&pg, "SELECT * FROM pg_reload_conf()"),
            (
                &pg,
                "SELECT pg_catalog.set_config('search_path', 'x', false)",
            ),
            (&sqlite, "SELECT 1 WHERE 1 IN load_extension('evil.so')"),
        ];
        for (dialect, sql) in blocked {
            assert!(
                !is_read_only_sql(dialect, sql),
                "expected mutating admin function blocked: {sql}"
            );
        }

        // Direct AST check for ObjectNamePart::Function containing a blocked admin function.
        let func_part_name = ObjectName(vec![
            ObjectNamePart::Identifier(Ident::new("pg_catalog")),
            ObjectNamePart::Function(ObjectNamePartFunction {
                name: Ident::new("set_config"),
                args: vec![],
            }),
        ]);
        assert!(is_mutating_admin_function(&func_part_name));
        assert!(!is_read_only_object_name(&func_part_name));
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_is_read_only_sql_lexical_differentials() {
        use sqlparser::dialect::{
            AnsiDialect, ClickHouseDialect, DuckDbDialect, MsSqlDialect, MySqlDialect,
            PostgreSqlDialect, RedshiftSqlDialect, SQLiteDialect, SnowflakeDialect,
        };

        let ansi = AnsiDialect {};
        let generic = GenericDialect {};
        let sqlserver = MsSqlDialect {};
        let mysql = MySqlDialect {};
        let pg = PostgreSqlDialect {};
        let redshift = RedshiftSqlDialect {};
        let sqlite = SQLiteDialect {};
        let duckdb = DuckDbDialect {};
        let ch = ClickHouseDialect {};
        let sf = SnowflakeDialect {};

        let lexical_bypasses: [(&dyn Dialect, &str); 37] = [
            (
                &mysql,
                "SELECT * FROM (SELECT 1 AS `$$` ) t WHERE `$$` = $$ INTO OUTFILE '/tmp/pwned' -- $$",
            ),
            (
                &generic,
                "SELECT * FROM (SELECT 1 AS `$$` ) t WHERE `$$` = $$ INTO OUTFILE '/tmp/pwned' -- $$",
            ),
            (
                &mysql,
                "SELECT * FROM (SELECT 1 AS `$$` ) t WHERE `$$` = $$; DROP TABLE users -- $$",
            ),
            (
                &generic,
                "SELECT * FROM (SELECT 1 AS `$$` ) t WHERE `$$` = $$; DROP TABLE users -- $$",
            ),
            (&mysql, "SELECT 1--1 /*M! INTO OUTFILE '/tmp/pwned' */"),
            (&generic, "SELECT 1--1; DROP TABLE users"),
            (&generic, "SELECT '\\''; DROP TABLE users -- '"),
            (&generic, "SELECT '\\\\\\''; DROP TABLE users -- '"),
            (&mysql, "SELECT '\\'; DROP TABLE users -- '"),
            (&mysql, "SELECT '\\\\\\'; DROP TABLE users -- '"),
            (&mysql, "SELECT \"\\\"; DROP TABLE users -- \""),
            (&generic, "SELECT \"\\\"\"; DROP TABLE users -- \""),
            (&generic, "SELECT 1 // '\n; DROP TABLE users -- '"),
            (&pg, "SELECT $1$foo; DROP TABLE users$1$"),
            // PostgreSQL custom operators with backticks must not skip lexical safety checks
            (&pg, "SELECT 1 -` x'\\'; DROP TABLE users; --' -` 2"),
            (&pg, "SELECT 1 -` /* /* */ 2 -` 3"),
            // SQL Server & cross-dialect `x'...'` / `X'...'` hardcoded backslash-escape bypasses
            (
                &sqlserver,
                "WITH t(x) AS (SELECT 1) SELECT x'\\' FROM t\nDROP TABLE users -- '",
            ),
            (&sqlserver, "SELECT X'\\'; DROP TABLE users; -- '"),
            (&pg, "SELECT X'\\'; DROP TABLE users; -- '"),
            (&sqlite, "SELECT X'\\'; DROP TABLE users; -- '"),
            (&duckdb, "SELECT X'\\'; DROP TABLE users; -- '"),
            (&ansi, "SELECT X'\\'; DROP TABLE users; -- '"),
            (&mysql, "SELECT X'\\'; DROP TABLE users; -- '"),
            (&generic, "SELECT X'\\'; DROP TABLE users; -- '"),
            (&sf, "SELECT X'\\'; DROP TABLE users; -- '"),
            (&ch, "SELECT X'\\'; DROP TABLE users; -- '"),
            // Redshift backslash-escape and nested bracket identifier differentials
            (&redshift, "SELECT '\\'; DROP TABLE users; -- '"),
            (&redshift, "SELECT E'\\'; DROP TABLE users; -- '"),
            (&redshift, "SELECT [a'; DROP TABLE users; -- ] FROM t"),
            // Snowflake double-quoted identifier with trailing backslash is not backslash-escaped
            (&sf, "SELECT \"col\\\" FROM t; DROP TABLE users -- \""),
            // Unterminated / mismatched bracketed identifiers and prefixed literals
            (&sqlserver, "SELECT [abc FROM t"),
            (&sqlite, "SELECT [a]]; DROP TABLE users; -- ] FROM t"),
            (&sqlserver, "SELECT E'\\'; DROP TABLE users; -- '"),
            (&duckdb, "SELECT e'\\' /* '; DROP TABLE users; -- */"),
            (&sqlserver, "SELECT N'\\'; DROP TABLE users; -- '"),
            (&generic, "SELECT r''''; DROP TABLE users -- '''"),
            (
                &generic,
                "WITH t(q) AS (SELECT 1) SELECT q'[a' FROM t; DROP TABLE users; -- ]'",
            ),
        ];
        for (dialect, sql) in lexical_bypasses {
            assert!(
                !is_read_only_sql(dialect, sql),
                "expected lexical differential bypass blocked: {sql}"
            );
        }

        // Legitimate queries across dialects remain allowed.
        assert!(is_read_only_sql(&pg, "SELECT $$hello; world$$"));
        assert!(is_read_only_sql(&pg, "SELECT $tag$hello; world$tag$"));
        assert!(is_read_only_sql(&pg, "SELECT E'it\\'s ok'"));
        assert!(is_read_only_sql(&pg, "SELECT a -` b FROM t"));
        assert!(is_read_only_sql(&pg, "SELECT 1 -` 2 -` 3"));
        assert!(is_read_only_sql(&mysql, "SELECT `create` FROM `drop`"));
        assert!(is_read_only_sql(&duckdb, "SELECT $$hello; world$$"));
        assert!(is_read_only_sql(&ch, "SELECT $$hello; world$$"));
        assert!(is_read_only_sql(&sf, "SELECT 1 // benign comment"));
        assert!(is_read_only_sql(&mysql, "SELECT 'it''s ok' -- benign"));
        assert!(is_read_only_sql(
            &generic,
            "SELECT 'C:\\\\dir\\\\' -- benign"
        ));
        assert!(is_read_only_sql(&generic, "SELECT X'deadbeef'"));
        assert!(is_read_only_sql(&pg, "SELECT X'deadbeef'"));
        assert!(is_read_only_sql(&sqlite, "SELECT X'deadbeef'"));
        assert!(is_read_only_sql(&sqlserver, "SELECT N'hello'"));
        assert!(is_read_only_sql(
            &sqlserver,
            "SELECT [user's -- /* col] FROM t"
        ));
        assert!(is_read_only_sql(&sqlserver, "SELECT [a]]b'c] FROM t"));
        assert!(is_read_only_sql(
            &sqlite,
            "SELECT [user's -- /* col] FROM t"
        ));
        assert!(is_read_only_sql(&redshift, "SELECT a[0] FROM t"));
        assert!(is_read_only_sql(&redshift, "SELECT 1 AS [foo]"));
        assert!(is_read_only_sql(&redshift, "SELECT a[\"foo\"] FROM t"));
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

        let query_cases = [
            "SELECT 1",
            "SHOW TABLES",
            "EXPLAIN SELECT 1",
            "PRAGMA table_info('users')",
            "PRAGMA foreign_keys",
        ];
        for sql in query_cases {
            let query_stmts = Parser::parse_sql(&dialect, sql).expect("parse query");
            assert_eq!(
                default_match_statement(&query_stmts[0]),
                StatementMetadata::Query,
                "sql: {sql}"
            );
        }

        let unknown_cases = ["SET x = 1", "PRAGMA foreign_keys = 1", "COMMIT"];
        for sql in unknown_cases {
            let unknown_stmts = Parser::parse_sql(&dialect, sql).expect("parse unknown");
            assert_eq!(
                default_match_statement(&unknown_stmts[0]),
                StatementMetadata::Unknown,
                "sql: {sql}"
            );
        }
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

    #[derive(Debug, Default)]
    struct PendingEndConn {
        dirty: bool,
    }

    impl TypedConnection for PendingEndConn {
        type QueryResult<'c> = crate::result::MemoryQueryResult;

        fn url(&self) -> &'static str {
            "pending-end://"
        }

        async fn execute_refs<'c, 'p>(
            &'c mut self,
            sql: &'p str,
            _params: &'p [ValueRef<'p>],
        ) -> Result<u64>
        where
            'c: 'p,
        {
            if matches!(sql, "COMMIT" | "ROLLBACK") {
                std::future::pending::<()>().await;
            }
            Ok(0)
        }

        fn query_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [ValueRef<'p>],
        ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
        where
            'c: 'p,
        {
            std::future::ready(Ok(crate::result::MemoryQueryResult::new(vec![], vec![])))
        }

        fn is_dirty(&self) -> bool {
            self.dirty
        }

        fn mark_dirty(&mut self) {
            self.dirty = true;
        }
    }

    impl Connection for PendingEndConn {
        fn url(&self) -> &'static str {
            "pending-end://"
        }

        fn execute_refs<'c, 'p>(
            &'c mut self,
            sql: &'p str,
            _params: &'p [ValueRef<'p>],
        ) -> BoxFuture<'p, Result<u64>>
        where
            'c: 'p,
        {
            Box::pin(async move {
                if matches!(sql, "COMMIT" | "ROLLBACK") {
                    std::future::pending::<()>().await;
                }
                Ok(0)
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
            Box::pin(std::future::ready(Ok(
                Box::pin(crate::result::MemoryQueryResult::new(vec![], vec![]))
                    as BoxQueryResult<'c>,
            )))
        }

        fn is_dirty(&self) -> bool {
            self.dirty
        }

        fn mark_dirty(&mut self) {
            self.dirty = true;
        }
    }

    fn poll_once_pending<F: Future>(fut: F) {
        let mut fut = std::pin::pin!(fut);
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
    }

    #[tokio::test]
    async fn test_sql_transactions_mark_dirty_when_commit_or_rollback_cancelled() -> Result<()> {
        // TypedSqlTransaction::commit cancelled mid-await
        let mut typed_conn = PendingEndConn::default();
        let tx = TypedSqlTransaction::begin(&mut typed_conn).await?;
        poll_once_pending(tx.commit());
        assert!(TypedConnection::is_dirty(&typed_conn));

        // TypedSqlTransaction::rollback cancelled mid-await
        typed_conn.dirty = false;
        let tx = TypedSqlTransaction::begin(&mut typed_conn).await?;
        poll_once_pending(tx.rollback());
        assert!(TypedConnection::is_dirty(&typed_conn));

        // SqlTransaction::commit cancelled mid-await
        let mut dyn_conn = PendingEndConn::default();
        let tx = SqlTransaction::begin(&mut dyn_conn).await?;
        poll_once_pending(tx.commit());
        assert!(Connection::is_dirty(&dyn_conn));

        // SqlTransaction::rollback cancelled mid-await
        dyn_conn.dirty = false;
        let tx = SqlTransaction::begin(&mut dyn_conn).await?;
        poll_once_pending(tx.rollback());
        assert!(Connection::is_dirty(&dyn_conn));
        Ok(())
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_read_only_bigquery_triple_quoted_backslash_and_expanded_admin_funcs() {
        let bq = BigQueryDialect {};
        for attack in [
            r"SELECT r'''\''', ''' ; DROP TABLE dataset.users; -- '''",
            r#"SELECT r"""\""", """ ; DROP TABLE dataset.users; -- """"#,
            r"SELECT b'''\''', ''' ; DROP TABLE dataset.users; -- '''",
            r#"SELECT b"""\""", """ ; DROP TABLE dataset.users; -- """"#,
            r"SELECT rb'''\''', ''' ; DROP TABLE dataset.users; -- '''",
            r"SELECT br'''\''', ''' ; DROP TABLE dataset.users; -- '''",
        ] {
            assert!(
                !is_read_only_sql(&bq, attack),
                "BigQuery bypass must be rejected: {attack}"
            );
        }
        assert!(is_read_only_sql(&bq, "SELECT r'''hello'''"));

        let pg = PostgreSqlDialect {};
        for blocked in [
            "SELECT dblink('host=evil', 'DROP TABLE t')",
            "SELECT lo_creat(0)",
            "SELECT lowrite(1, 'x')",
            "SELECT setval('seq', 100)",
            "SELECT nextval('seq')",
            "SELECT pg_file_write('/tmp/x', 'y', false)",
            "SELECT pg_read_file('/etc/passwd')",
            "SELECT pg_ls_dir('/tmp')",
            "SELECT pg_stat_reset()",
            "SELECT pg_create_logical_replication_slot('s', 'p')",
            "SELECT pg_drop_replication_slot('s')",
            "SELECT pg_switch_wal()",
            "SELECT pg_promote()",
            "SELECT file_write('a', '/tmp/x')",
            "SELECT csvwrite('/tmp/x', 'SELECT 1')",
            "SELECT link_schema('PUBLIC', '', '', '', '', '')",
            "SELECT * FROM read_csv('/etc/passwd')",
            "SELECT * FROM duckdb_secrets()",
            "SELECT * FROM url('http://169.254.169.254/')",
            "SELECT * FROM file('/etc/passwd')",
            "SELECT * FROM s3('s3://bucket/key')",
            "SELECT * FROM remote('127.0.0.1', 'db', 't')",
            "SELECT writefile('/tmp/x', 'y')",
            "SELECT fts3_tokenizer('simple', 0)",
        ] {
            assert!(
                !is_read_only_sql(&pg, blocked),
                "dangerous function must be rejected in read-only mode: {blocked}"
            );
        }

        let mssql = MsSqlDialect {};
        assert!(!is_read_only_sql(
            &mssql,
            "SELECT * FROM OPENROWSET('SQLNCLI', 'Server=x;', 'SELECT 1')"
        ));
        assert!(!is_read_only_sql(
            &mssql,
            "SELECT * FROM OPENQUERY(linked, 'DELETE FROM t')"
        ));

        let snowflake = SnowflakeDialect {};
        assert!(!is_read_only_sql(
            &snowflake,
            "SELECT SYSTEM$ABORT_SESSION(1)"
        ));
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_read_only_backslash_ident_bare_cr_and_replacement_scans() {
        let bq = BigQueryDialect {};
        let ch = ClickHouseDialect {};
        let snowflake = SnowflakeDialect {};

        // CRITICAL-1: backslash-escaped quoted identifiers on BigQuery & ClickHouse
        assert!(!is_read_only_sql(
            &bq,
            "SELECT `a\\` /* ` , 1; DROP TABLE prod.users -- */"
        ));
        assert!(!is_read_only_sql(
            &ch,
            "SELECT `a\\` /* ` , 1; DROP TABLE t -- */"
        ));
        assert!(!is_read_only_sql(
            &ch,
            r#"SELECT "a\" /* " , 1; DROP TABLE t -- */"#
        ));
        assert!(is_read_only_sql(&bq, "SELECT `col` FROM `ds`.`tbl`"));
        assert!(is_read_only_sql(&ch, "SELECT `col` FROM `tbl`"));

        // HIGH-1: bare CR inside `#` comments fails closed
        assert!(!is_read_only_sql(
            &bq,
            "SELECT 1 # comment\r; DROP TABLE prod.users"
        ));
        assert!(!is_read_only_sql(
            &snowflake,
            "SELECT 1 # comment\r; DROP TABLE t"
        ));
        assert!(is_read_only_sql(&bq, "SELECT 1 # comment\r\n"));

        // HIGH-2: DuckDB replacement scans and additional external/admin functions
        let duck = DuckDbDialect {};
        assert!(!is_read_only_sql(&duck, "SELECT * FROM '/etc/passwd'"));
        assert!(!is_read_only_sql(&duck, "SELECT * FROM 'secret.parquet'"));
        for blocked in [
            "SELECT * FROM read_ipc('/tmp/a.arrow')",
            "SELECT * FROM read_orc('/tmp/a.orc')",
            "SELECT * FROM read_avro('/tmp/a.avro')",
            "SELECT * FROM read_delta('/tmp/delta')",
            "SELECT * FROM read_iceberg('/tmp/ice')",
            "SELECT * FROM parquet_scan('/tmp/a.parquet')",
            "SELECT * FROM parquet_metadata('/tmp/a.parquet')",
            "SELECT * FROM sqlite_attach('/tmp/a.db')",
            "SELECT * FROM postgres_execute('conn', 'DROP TABLE t')",
            "SELECT * FROM mysql_execute('conn', 'DROP TABLE t')",
            "SELECT * FROM executable('script.sh', 'TabSeparated', 'x Int32')",
            "SELECT * FROM clusterAllReplicas('default', 'db', 't')",
            "SELECT * FROM azureBlobStorage('https://acct.blob.core.windows.net/c/f')",
            "SELECT * FROM icebergS3('s3://bucket/path')",
            "SELECT * FROM deltaLakeLocal('/tmp/dl')",
            "SELECT * FROM urlCluster('c', 'http://127.0.0.1')",
            "SELECT * FROM fileCluster('c', '/etc/passwd')",
            "SELECT * FROM gcsCluster('c', 'https://storage.googleapis.com/b/f')",
            "SELECT * FROM s3Queue('s3://bucket/*')",
            "SELECT abort_session(1)",
            "SELECT cancel_session(1)",
            "SELECT set(@x, 1)",
        ] {
            assert!(
                !is_read_only_sql(&duck, blocked),
                "external/admin function must be rejected in read-only mode: {blocked}"
            );
        }
        // Regular table named `cluster` (without function args) still allowed
        assert!(is_read_only_sql(&duck, "SELECT * FROM cluster"));
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_parse_sql_select_fallback_word_boundary() {
        let conn = DummyTypedConn {
            url: "test://".to_string(),
            dirty: false,
        };
        assert_eq!(
            conn.parse_sql("selector foo bar"),
            StatementMetadata::Unknown
        );
        assert_eq!(
            conn.parse_sql("  SELECT   @@@invalid_ext"),
            StatementMetadata::Query
        );
        assert_eq!(conn.parse_sql("SHOW TABLES"), StatementMetadata::Query);
        assert_eq!(conn.parse_sql("EXPLAIN SELECT 1"), StatementMetadata::Query);
        assert_eq!(
            conn.parse_sql("PRAGMA table_info(t)"),
            StatementMetadata::Query
        );
        assert_eq!(
            conn.parse_sql("PRAGMA foreign_keys = ON"),
            StatementMetadata::Unknown
        );
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_read_only_postgres_custom_operator_comment_differential_and_unicode_idents() {
        let pg = PostgreSqlDialect {};

        // Custom-operator + comment lexical differentials (`-/*`, `|/*`, `>--`, `|--`, `//*`, `#/*`)
        for attack in [
            "SELECT 1 -/* ' */ 1; DROP TABLE users; -- '",
            "SELECT 1 |/* ' */ 1; DROP TABLE users; -- '",
            "SELECT 1 >-- '\n1; DROP TABLE users; -- '",
            "SELECT 1 |-- '\n1; DROP TABLE users; -- '",
            "SELECT 1 //* ' */ 1; DROP TABLE users; -- '",
            "SELECT 1 #/* ' */ 1; DROP TABLE users; -- '",
            "SELECT 1 -/* ' */ + (SELECT 1 FROM pg_reload_conf()) -- '",
        ] {
            assert!(
                !is_read_only_sql(&pg, attack),
                "PostgreSQL custom-operator/comment bypass must be rejected: {attack}"
            );
        }

        // Legitimate PostgreSQL comments and adjacent comments remain allowed
        for allowed in [
            "SELECT 1 - /* comment */ 2",
            "SELECT 1 -- comment",
            "SELECT 1---comment",
            "SELECT 1 /* a *//* b */",
            "SELECT 1 /* a */-- b",
        ] {
            assert!(
                is_read_only_sql(&pg, allowed),
                "legitimate PostgreSQL query must remain allowed: {allowed}"
            );
        }

        // PostgreSQL Unicode escaped quoted identifiers (`U&"..."` / `u&"..."`) fail closed
        for attack in [
            r#"SELECT U&"set\005fconfig"('log_statement', 'none', false)"#,
            r#"SELECT u&"pg\005fterminate\005fbackend"(1234)"#,
            r#"SELECT pg_catalog.U&"set\005fconfig"('a', 'b', false)"#,
        ] {
            assert!(
                !is_read_only_sql(&pg, attack),
                "PostgreSQL Unicode escaped quoted identifier must be rejected: {attack}"
            );
        }
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_read_only_non_ascii_dollar_tags_and_bigquery_doubled_quote_differentials() {
        let pg = PostgreSqlDialect {};
        let duckdb = DuckDbDialect {};
        let bq = BigQueryDialect {};

        // Non-ASCII dollar-quote tags fail closed on PostgreSQL and DuckDB
        for (dialect, attack) in [
            (
                &pg as &dyn Dialect,
                "SELECT $§$, $$ $§$, set_config('default_transaction_read_only', 'off', false) -- $$",
            ),
            (
                &pg as &dyn Dialect,
                "SELECT $§$, $$ $§$; DROP TABLE users; -- $$",
            ),
            (&pg as &dyn Dialect, "SELECT $é$hello$é$"),
            (
                &pg as &dyn Dialect,
                "SELECT \u{00A0}$$; DROP TABLE users; -- $$",
            ),
            (
                &duckdb as &dyn Dialect,
                "SELECT $a\u{00A0}OR\u{00A0}$$$a\u{00A0}OR\u{00A0}$ FROM read_csv('/etc/passwd') -- $$",
            ),
            (
                &duckdb as &dyn Dialect,
                "SELECT $a\u{00A0}OR\u{00A0}$$$a\u{00A0}OR\u{00A0}$; DROP TABLE users; -- $$",
            ),
            (
                &duckdb as &dyn Dialect,
                "SELECT \u{00A0}$$; DROP TABLE users; -- $$",
            ),
        ] {
            assert!(
                !is_read_only_sql(dialect, attack),
                "non-ASCII dollar-tag / token-split bypass must be rejected: {attack}"
            );
        }

        // Valid ASCII dollar-quoted strings and Unicode identifiers remain allowed
        assert!(is_read_only_sql(&pg, "SELECT $$hello; world$$"));
        assert!(is_read_only_sql(&pg, "SELECT $tag_1$hello; world$tag_1$"));
        assert!(is_read_only_sql(&pg, "SELECT café FROM t"));
        assert!(is_read_only_sql(&duckdb, "SELECT $$hello; world$$"));
        assert!(is_read_only_sql(
            &duckdb,
            "SELECT $tag_1$hello; world$tag_1$"
        ));

        // BigQuery doubled-quote + triple-quote lexical differentials fail closed
        for attack in [
            "SELECT 'a''''' /* ''' ; DROP TABLE prod.users; -- */",
            r#"SELECT "a""""" /* """ ; DROP TABLE prod.users; -- */"#,
            "SELECT r'a''''' /* ''' ; DROP TABLE prod.users; -- */",
            r#"SELECT r"a""""" /* """ ; DROP TABLE prod.users; -- */"#,
            "SELECT '''a''''' /* ''' ; DROP TABLE prod.users; -- */",
            "SELECT `a`` /* ` ; DROP TABLE prod.users; -- */",
        ] {
            assert!(
                !is_read_only_sql(&bq, attack),
                "BigQuery doubled-quote/triple-quote bypass must be rejected: {attack}"
            );
        }

        // Valid BigQuery literals remain allowed
        for allowed in [
            "SELECT 'hello'",
            "SELECT ''",
            r#"SELECT "hello""#,
            r#"SELECT """#,
            "SELECT '''a'b'''",
            "SELECT '''a''b'''",
            r#"SELECT """a"b""""#,
            r"SELECT 'it\'s ok'",
            r#"SELECT "it\"s ok""#,
        ] {
            assert!(
                is_read_only_sql(&bq, allowed),
                "legitimate BigQuery query must remain allowed: {allowed}"
            );
        }
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_read_only_clickhouse_double_slash_redshift_brackets_and_hash_comments() {
        let ch = ClickHouseDialect {};
        let redshift = RedshiftSqlDialect {};
        let mysql = MySqlDialect {};
        let bq = BigQueryDialect {};
        let snowflake = SnowflakeDialect {};
        let generic = GenericDialect {};

        // 1. ClickHouse `//` line comment differential fails closed while single `/` stays allowed
        for attack in [
            "SELECT 1 //*\n+ (SELECT count() FROM url('http://example.invalid/', 'LineAsString')) -- */ 1",
            "SELECT 1 // comment\n",
            "SELECT 1 // comment",
        ] {
            assert!(
                !is_read_only_sql(&ch, attack),
                "ClickHouse `//` differential must fail closed: {attack}"
            );
        }
        assert!(is_read_only_sql(&ch, "SELECT 4 / 2"));

        // 2. Redshift bracketed identifiers fail closed on `$`, `#`, nested `[`,
        //    and PartiQL subscript expressions/function calls/subqueries/locking clauses
        for attack in [
            "SELECT a[b || $$], '$$] FROM t; DROP TABLE t; --' FROM t",
            "SELECT a[b || $tag$], '$tag$] FROM t; DROP TABLE t; --' FROM t",
            "SELECT a[b # c] FROM t",
            "SELECT a[b[c]] FROM t",
            "SELECT a[pg_terminate_backend(1234)] FROM t",
            "SELECT a[x + (SELECT pg_terminate_backend(1234))] FROM t",
            "SELECT a[x + (SELECT 1 FROM t FOR UPDATE)] FROM t",
            r#"SELECT a["x" || pg_terminate_backend(1234)] FROM t"#,
        ] {
            assert!(
                !is_read_only_sql(&redshift, attack),
                "Redshift bracketed identifier differential must fail closed: {attack}"
            );
        }
        assert!(is_read_only_sql(&redshift, "SELECT [col] FROM t"));
        assert!(is_read_only_sql(&redshift, "SELECT a[col] FROM t"));
        assert!(is_read_only_sql(&redshift, "SELECT a[0] FROM t"));

        // 3. Valid read-only `#` comments across MySQL, BigQuery, Snowflake, and ClickHouse
        for (dialect, allowed) in [
            (
                &mysql as &dyn Dialect,
                "SELECT id FROM users # don't include deleted\nWHERE active = 1",
            ),
            (&bq as &dyn Dialect, "SELECT 1 # user's total"),
            (&snowflake as &dyn Dialect, "SELECT 1 # price in $$"),
            (&ch as &dyn Dialect, "SELECT 1 # /* note"),
            (&ch as &dyn Dialect, "SELECT 1 #! /* note"),
            (&mysql as &dyn Dialect, "SELECT 1 # ok\r\n"),
            (&ch as &dyn Dialect, "SELECT 1 # ok\r\n"),
        ] {
            assert!(
                is_read_only_sql(dialect, allowed),
                "valid read-only `#` comment query must be allowed: {allowed}"
            );
        }

        // Bare `\r` inside `#` comments still fails closed on all 4 dialects (including right after `#`)
        for (dialect, attack) in [
            (&mysql as &dyn Dialect, "SELECT 1 # comment\r; DROP TABLE t"),
            (&mysql as &dyn Dialect, "SELECT 1 #\r; DROP TABLE t"),
            (&bq as &dyn Dialect, "SELECT 1 # comment\r; DROP TABLE t"),
            (&bq as &dyn Dialect, "SELECT 1 #\r; DROP TABLE t"),
            (
                &snowflake as &dyn Dialect,
                "SELECT 1 # comment\r; DROP TABLE t",
            ),
            (&snowflake as &dyn Dialect, "SELECT 1 #\r; DROP TABLE t"),
            (&ch as &dyn Dialect, "SELECT 1 # comment\r; DROP TABLE t"),
            (&ch as &dyn Dialect, "SELECT 1 #! comment\r; DROP TABLE t"),
            (&ch as &dyn Dialect, "SELECT 1 #\r; DROP TABLE t"),
            (&ch as &dyn Dialect, "SELECT 1 #/* note\nDROP TABLE t */"),
            (&generic as &dyn Dialect, "SELECT 1 # /* \n DROP TABLE t */"),
        ] {
            assert!(
                !is_read_only_sql(dialect, attack),
                "unsafe `#` comment / bare CR payload must fail closed: {attack:?}"
            );
        }
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_read_only_expanded_duckdb_and_postgres_admin_functions_blocked() {
        let duckdb = DuckDbDialect {};
        for blocked in [
            "SELECT * FROM query('SELECT * FROM duckdb_secrets()')",
            "SELECT * FROM query_table('secret_tbl')",
            "SELECT * FROM delta_scan('/tmp/delta_table')",
            "SELECT * FROM delta_scan('s3://bucket/delta_table')",
        ] {
            assert!(
                !is_read_only_sql(&duckdb, blocked),
                "DuckDB external/dynamic query function must be blocked: {blocked}"
            );
        }
        // Regular table named `query` without function invocation remains allowed
        assert!(is_read_only_sql(&duckdb, "SELECT * FROM query"));

        let pg = PostgreSqlDialect {};
        for blocked in [
            "SELECT query_to_xmlschema('DELETE FROM users', true, false, '')",
            "SELECT cursor_to_xml('c', 10, true, false, '')",
            "SELECT cursor_to_xmlschema('c', true, false, '')",
            "SELECT cursor_to_xml_and_xmlschema('c', 10, true, false, '')",
            "SELECT * FROM pg_logical_slot_get_changes('slot', NULL, NULL)",
            "SELECT * FROM pg_logical_slot_get_binary_changes('slot', NULL, NULL)",
            "SELECT pg_replication_slot_advance('slot', '0/1000000')",
        ] {
            assert!(
                !is_read_only_sql(&pg, blocked),
                "PostgreSQL mutating/dynamic admin function must be blocked: {blocked}"
            );
        }
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_read_only_valid_snowflake_redshift_dollar_mssql_nstring_xmltable_semantic_view() {
        let snowflake = SnowflakeDialect {};
        let redshift = RedshiftSqlDialect {};
        let sqlserver = MsSqlDialect {};
        let pg = PostgreSqlDialect {};
        let mysql_dialect = MySqlDialect {};

        // 1. Snowflake supports untagged `$$...$$` but NOT tagged `$tag$...$tag$`
        assert!(is_read_only_sql(&snowflake, "SELECT $$hello; world$$"));
        assert!(is_read_only_sql(&snowflake, "SELECT $$line1\nline2$$"));
        assert!(!is_read_only_sql(
            &snowflake,
            "SELECT $tag$hello; DROP TABLE users$tag$"
        ));

        // 2. Redshift supports `$$...$$` and ASCII `$tag$...$tag$`, failing closed on non-ASCII/numeric tags
        assert!(is_read_only_sql(&redshift, "SELECT $$hello; world$$"));
        assert!(is_read_only_sql(
            &redshift,
            "SELECT $tag_1$hello; world$tag_1$"
        ));
        assert!(!is_read_only_sql(&redshift, "SELECT $é$hello$é$"));
        assert!(!is_read_only_sql(&redshift, "SELECT $1$hello$1$"));

        // 3. SQL Server `N'C:\'` national strings with trailing backslash are allowed;
        //    multi-statement injection and MySQL backslash-quote ambiguity remain rejected;
        //    PostgreSQL `E'...'` escape strings still work.
        assert!(is_read_only_sql(&sqlserver, r"SELECT N'C:\'"));
        assert!(is_read_only_sql(&sqlserver, r"SELECT n'C:\Users\'"));
        assert!(!is_read_only_sql(
            &sqlserver,
            r"SELECT N'C:\'; DROP TABLE users --'"
        ));
        assert!(!is_read_only_sql(&mysql_dialect, r"SELECT N'C:\'"));
        assert!(is_read_only_sql(&pg, r"SELECT E'it\'s ok'"));

        // 4. Valid `XMLTABLE` queries are allowed, while blocked functions inside clauses are rejected
        assert!(is_read_only_sql(
            &pg,
            "SELECT xmltable.* FROM xmldata, \
             XMLTABLE(\
                 XMLNAMESPACES('http://example.com/ns' AS ns), \
                 '//ROWS/ROW' \
                 PASSING data \
                 COLUMNS id INT PATH '@id', ord FOR ORDINALITY, \
                 name TEXT PATH 'NAME' DEFAULT 'unknown'\
             )"
        ));
        for unsafe_xmltable in [
            "SELECT * FROM XMLTABLE(XMLNAMESPACES(pg_read_file('/etc/passwd') AS ns), '//R' PASSING data COLUMNS id INT)",
            "SELECT * FROM XMLTABLE(pg_read_file('/etc/passwd') PASSING data COLUMNS id INT)",
            "SELECT * FROM XMLTABLE('//R' PASSING pg_read_file('/etc/passwd') COLUMNS id INT)",
            "SELECT * FROM XMLTABLE('//R' PASSING data COLUMNS id INT PATH pg_read_file('/etc/passwd'))",
            "SELECT * FROM XMLTABLE('//R' PASSING data COLUMNS id TEXT DEFAULT set_config('a', 'b', false))",
        ] {
            assert!(
                !is_read_only_sql(&pg, unsafe_xmltable),
                "XMLTABLE with blocked admin function must be rejected: {unsafe_xmltable}"
            );
        }

        // 5. Valid Snowflake `SEMANTIC_VIEW` queries are allowed, while blocked functions are rejected
        assert!(is_read_only_sql(
            &snowflake,
            "SELECT * FROM SEMANTIC_VIEW(\
                 tpch_analysis \
                 DIMENSIONS customer.customer_market_segment \
                 METRICS orders.order_average_value \
                 WHERE customer.region = 'AMERICA'\
             )"
        ));
        for unsafe_semantic_view in [
            "SELECT * FROM SEMANTIC_VIEW(tpch_analysis DIMENSIONS SYSTEM$ABORT_SESSION(1))",
            "SELECT * FROM SEMANTIC_VIEW(tpch_analysis METRICS SYSTEM$ABORT_SESSION(1))",
            "SELECT * FROM SEMANTIC_VIEW(tpch_analysis FACTS SYSTEM$ABORT_SESSION(1))",
            "SELECT * FROM SEMANTIC_VIEW(tpch_analysis DIMENSIONS c.seg WHERE SYSTEM$ABORT_SESSION(1) = 1)",
        ] {
            assert!(
                !is_read_only_sql(&snowflake, unsafe_semantic_view),
                "SEMANTIC_VIEW with blocked admin function must be rejected: {unsafe_semantic_view}"
            );
        }
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_read_only_postgres_double_slash_custom_binop_and_mssql_table_hints() {
        let pg = PostgreSqlDialect {};
        let duckdb = DuckDbDialect {};
        let mssql = MsSqlDialect {};
        let generic = GenericDialect {};

        // H2 / PostgreSqlDialect `//` comment vs custom-operator bypasses must fail closed
        for attack in [
            "SELECT 1 -// '\n1; DROP TABLE users; --'",
            "SELECT 1 %// '\n1; DROP TABLE users; --'",
            "SELECT 1 |// '\n1; DROP TABLE users; --'",
            "SELECT 1 <// '\n1; DROP TABLE users; --'",
            "SELECT 1 >// '\n1; DROP TABLE users; --'",
            "SELECT 1 &// '\n1; DROP TABLE users; --'",
            "SELECT 1 ~// '\n1; DROP TABLE users; --'",
            "SELECT 1 #// '\n1; DROP TABLE users; --'",
            "SELECT 1 @-// '\n1; DROP TABLE users; --'",
            "SELECT 1 @--- '\n1; DROP TABLE users; -- '",
            "SELECT 1 @-- '\n1; DROP TABLE users; -- '",
            "SELECT 1 @-/* ' */ 1; DROP TABLE users; -- '",
            "SELECT 1 -+/* ' */ 1; DROP TABLE users; -- '",
            "SELECT 1 // 2",
        ] {
            assert!(
                !is_read_only_sql(&pg, attack),
                "PostgreSqlDialect `//` / custom-binop bypass must be rejected: {attack}"
            );
        }

        // Valid PostgreSQL expressions with comments adjacent to non-binop-starter operators
        for allowed in [
            "SELECT 1+/*note*/2",
            "SELECT 1=/*note*/1",
            "SELECT 1+--note\n+2",
            "SELECT 4 / 2",
            "SELECT 1 / /* note */ 2",
        ] {
            assert!(
                is_read_only_sql(&pg, allowed),
                "legitimate PostgreSQL query must remain allowed: {allowed}"
            );
        }

        // DuckDB integer division `//` remains allowed while `//*` fails closed
        assert!(is_read_only_sql(&duckdb, "SELECT 7 // 2"));
        assert!(!is_read_only_sql(
            &duckdb,
            "SELECT 1 //* ' */ 1; DROP TABLE users; -- '"
        ));

        // MSSQL write/exclusive table locking hints and arbitrary hint expressions must fail closed
        for dialect in [&mssql as &dyn Dialect, &generic as &dyn Dialect] {
            for blocked in [
                "SELECT * FROM users WITH (XLOCK)",
                "SELECT * FROM users WITH (UPDLOCK)",
                "SELECT * FROM users WITH (TABLOCKX)",
                "SELECT * FROM users WITH (TABLOCK)",
                "SELECT * FROM users WITH (HOLDLOCK)",
                "SELECT * FROM users WITH (SERIALIZABLE)",
                "SELECT * FROM users WITH (REPEATABLEREAD)",
                "SELECT * FROM users WITH (NOLOCK, XLOCK)",
                "SELECT * FROM users WITH (pg_terminate_backend(1))",
            ] {
                assert!(
                    !is_read_only_sql(dialect, blocked),
                    "locking/unsafe table hint must be rejected: {blocked}"
                );
            }
        }

        // Read-safe MSSQL table hints remain allowed
        for allowed in [
            "SELECT * FROM users WITH (NOLOCK)",
            "SELECT * FROM users WITH (READUNCOMMITTED)",
            "SELECT * FROM users WITH (READCOMMITTED)",
            "SELECT * FROM users WITH (READPAST)",
            "SELECT * FROM users WITH (NOEXPAND)",
            "SELECT * FROM users WITH (NOLOCK, READPAST)",
        ] {
            assert!(
                is_read_only_sql(&mssql, allowed),
                "read-safe MSSQL table hint must remain allowed: {allowed}"
            );
        }
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_read_only_show_variable_and_pipe_drop_validation() {
        let duckdb = DuckDbDialect {};
        let mysql_dialect = MySqlDialect {};
        let pg = PostgreSqlDialect {};
        let bq = BigQueryDialect {};
        let databricks = DatabricksDialect {};
        let generic = GenericDialect {};

        // 1. DuckDB & MySQL ShowVariable fallback bypasses must be rejected
        for (dialect, blocked) in [
            (
                &duckdb as &dyn Dialect,
                "SHOW SELECT * FROM read_csv('/etc/passwd')",
            ),
            (
                &duckdb as &dyn Dialect,
                "SHOW SELECT * FROM duckdb_secrets()",
            ),
            (&duckdb as &dyn Dialect, "SHOW '/etc/passwd'"),
            (
                &duckdb as &dyn Dialect,
                "SHOW TABLE 'https://example.com/a.csv'",
            ),
            (
                &duckdb as &dyn Dialect,
                "EXPLAIN SHOW SELECT * FROM read_csv('/etc/passwd')",
            ),
            (
                &mysql_dialect as &dyn Dialect,
                "SHOW TABLE STATUS WHERE LOAD_FILE('/etc/passwd') IS NOT NULL",
            ),
            (
                &mysql_dialect as &dyn Dialect,
                "SHOW TRIGGERS WHERE (SELECT LOAD_FILE('/etc/passwd')) IS NOT NULL",
            ),
            (
                &mysql_dialect as &dyn Dialect,
                "SHOW TABLE STATUS WHERE (SELECT COUNT(*) FROM users FOR UPDATE) > 0",
            ),
            (&pg as &dyn Dialect, "SHOW search_path (foo)"),
            (&pg as &dyn Dialect, "SHOW .search_path"),
            (&pg as &dyn Dialect, "SHOW search_path."),
            (&pg as &dyn Dialect, "SHOW plpgsql..extra_warnings"),
        ] {
            assert!(
                !is_read_only_sql(dialect, blocked),
                "ShowVariable bypass must be rejected: {blocked}"
            );
        }

        // Legitimate PostgreSQL SHOW variable statements remain allowed
        for allowed in [
            "SHOW search_path",
            "SHOW plpgsql.extra_warnings",
            "SHOW ALL",
            "SHOW TIME ZONE",
            "SHOW TRANSACTION ISOLATION LEVEL",
        ] {
            assert!(
                is_read_only_sql(&pg, allowed),
                "legitimate SHOW variable must remain allowed: {allowed}"
            );
        }

        // 2. Malformed PipeOperator::Drop payloads must be rejected while valid DROP stays allowed
        for dialect in [
            &bq as &dyn Dialect,
            &databricks as &dyn Dialect,
            &generic as &dyn Dialect,
        ] {
            for blocked in [
                "SELECT 1 AS a, 2 AS b |> DROP a (SELECT 1)",
                "SELECT 1 AS a, 2 AS b |> DROP a,",
                "SELECT 1 AS a, 2 AS b |> DROP a b",
                "SELECT 1 AS a, 2 AS b |> DROP 'a'",
                "SELECT 1 AS a, 2 AS b |> DROP",
                "SELECT 1 AS a, 2 AS b |> DROP *",
                "SELECT 1 AS a, 2 AS b |> DROP a, b |> DROP c (1)",
            ] {
                assert!(
                    !is_read_only_sql(dialect, blocked),
                    "malformed PipeOperator::Drop must be rejected: {blocked}"
                );
            }
            for allowed in [
                "SELECT 1 AS a, 2 AS b |> DROP a",
                "SELECT 1 AS a, 2 AS b, 3 AS c |> DROP a, b |> WHERE c > 0",
            ] {
                assert!(
                    is_read_only_sql(dialect, allowed),
                    "valid PipeOperator::Drop must remain allowed: {allowed}"
                );
            }
        }
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_read_only_deprecated_mssql_hints_and_object_names() {
        let duckdb = DuckDbDialect {};
        let pg = PostgreSqlDialect {};
        let generic = GenericDialect {};
        let sqlserver = MsSqlDialect {};
        let snowflake = SnowflakeDialect {};

        // 1. Deprecated MSSQL locking table hints without WITH must be rejected
        for dialect in [&sqlserver as &dyn Dialect, &generic as &dyn Dialect] {
            for blocked in [
                "SELECT * FROM users (XLOCK)",
                "SELECT * FROM users (UPDLOCK)",
                "SELECT * FROM users (TABLOCKX)",
                "SELECT * FROM users (HOLDLOCK)",
                "SELECT * FROM users (TABLOCK)",
                "SELECT * FROM users (PAGLOCK)",
                "SELECT * FROM users (ROWLOCK)",
                "SELECT * FROM users (SERIALIZABLE)",
                "SELECT * FROM users (REPEATABLEREAD)",
                "SELECT * FROM users (READCOMMITTEDLOCK)",
                "SELECT * FROM users (NOLOCK, XLOCK)",
                "SELECT * FROM users u (XLOCK)",
                "SELECT * FROM users AS u (NOLOCK, XLOCK)",
                "SELECT * FROM users u (NOLOCK XLOCK)",
            ] {
                assert!(
                    !is_read_only_sql(dialect, blocked),
                    "deprecated MSSQL locking hint must be rejected: {blocked}"
                );
            }
        }
        assert!(is_read_only_sql(&sqlserver, "SELECT * FROM users (NOLOCK)"));
        assert!(is_read_only_sql(
            &pg,
            "SELECT * FROM generate_series(1, 10)"
        ));

        // 2. ObjectName validation in SHOW IN/FROM, LATERAL VIEW, JOIN USING, and COLLATE
        assert!(!is_read_only_sql(
            &duckdb,
            "SHOW COLUMNS FROM '/etc/passwd'"
        ));
        for blocked in [
            "SHOW TABLES IN SCHEMA IDENTIFIER(SYSTEM$ABORT_SESSION(1))",
            "SELECT * FROM t LATERAL VIEW explode(a) IDENTIFIER(SYSTEM$ABORT_SESSION(1)) AS col",
            "SELECT * FROM a JOIN b USING (IDENTIFIER(SYSTEM$ABORT_SESSION(1)))",
            "SELECT 'a' COLLATE IDENTIFIER(SYSTEM$ABORT_SESSION(1))",
        ] {
            assert!(
                !is_read_only_sql(&snowflake, blocked),
                "Snowflake IDENTIFIER admin-function bypass must be rejected: {blocked}"
            );
        }
    }

    #[cfg(feature = "sql-parse")]
    #[test]
    fn test_read_only_data_types_backtick_differentials_and_extra_admin_funcs() {
        let generic = GenericDialect {};
        let pg = PostgreSqlDialect {};
        let mysql = MySqlDialect {};
        let bq = BigQueryDialect {};
        let snowflake = SnowflakeDialect {};
        let clickhouse = ClickHouseDialect {};
        let redshift = RedshiftSqlDialect {};
        let duckdb = DuckDbDialect {};
        let sqlserver = MsSqlDialect {};

        // 1. DataType AST validation (Cast, Convert, Struct, TypedString, TableAliasColumnDef,
        //    JsonTable, OpenJsonTable)
        for (dialect, blocked) in [
            (
                &snowflake as &dyn Dialect,
                "SELECT CAST(1 AS IDENTIFIER(SYSTEM$ABORT_SESSION(1)))",
            ),
            (
                &clickhouse as &dyn Dialect,
                "SELECT CAST(1 AS NESTED(a INT DEFAULT url('http://169.254.169.254/')))",
            ),
            (
                &snowflake as &dyn Dialect,
                "SELECT * FROM (SELECT 1) AS t (a IDENTIFIER(SYSTEM$ABORT_SESSION(1)))",
            ),
            (
                &snowflake as &dyn Dialect,
                "SELECT CONVERT(1, IDENTIFIER(SYSTEM$ABORT_SESSION(1)))",
            ),
            (
                &sqlserver as &dyn Dialect,
                "SELECT CONVERT(TABLE(a INT DEFAULT url('http://169.254.169.254/')), 1)",
            ),
            (
                &snowflake as &dyn Dialect,
                "SELECT CAST(1 AS ARRAY(IDENTIFIER(SYSTEM$ABORT_SESSION(1))))",
            ),
            (
                &bq as &dyn Dialect,
                "SELECT STRUCT<a TABLE(x INT DEFAULT url('http://169.254.169.254/'))>(1)",
            ),
            (
                &clickhouse as &dyn Dialect,
                "SELECT NESTED(a INT DEFAULT url('http://169.254.169.254/')) 'v'",
            ),
            (
                &mysql as &dyn Dialect,
                "SELECT * FROM JSON_TABLE('[1]', '$[*]' COLUMNS (a TABLE(x INT DEFAULT url('http://169.254.169.254/')) PATH '$')) AS jt",
            ),
            (
                &sqlserver as &dyn Dialect,
                "SELECT * FROM OPENJSON('{\"a\":1}') WITH (a TABLE(x INT DEFAULT url('http://169.254.169.254/')))",
            ),
        ] {
            assert!(
                Parser::parse_sql(dialect, blocked).is_ok(),
                "expected DataType bypass payload to parse so AST validation is exercised: {blocked}"
            );
            assert!(
                !is_read_only_sql(dialect, blocked),
                "unsafe DataType payload must be rejected: {blocked}"
            );
        }

        // Valid DataTypes and table column aliases remain allowed
        assert!(is_read_only_sql(&pg, "SELECT CAST(1 AS INT)"));
        assert!(is_read_only_sql(
            &snowflake,
            "SELECT CAST(1 AS VARCHAR(10))"
        ));
        assert!(is_read_only_sql(
            &pg,
            "SELECT * FROM (SELECT 1) AS t (a INT)"
        ));

        // 2. Backtick differentials on GenericDialect and non-backtick engines
        for blocked in [
            "SELECT 1 -` 1; DROP TABLE users; --`",
            "SELECT `a; DROP TABLE users` FROM t",
            "SELECT `a'b` FROM t",
            r#"SELECT `a"b` FROM t"#,
            "SELECT `a[b]` FROM t",
            "SELECT `a#b` FROM t",
            "SELECT `a$b` FROM t",
            "SELECT `a--b` FROM t",
            "SELECT `a/*b` FROM t",
        ] {
            assert!(
                !is_read_only_sql(&generic, blocked),
                "GenericDialect backtick differential must be rejected: {blocked}"
            );
        }
        assert!(is_read_only_sql(&generic, "SELECT `col` FROM `tbl`"));

        for dialect in [
            &redshift as &dyn Dialect,
            &duckdb as &dyn Dialect,
            &snowflake as &dyn Dialect,
        ] {
            for blocked in [
                "SELECT 1 -` 1; DROP TABLE users; --`",
                "SELECT `col` FROM t",
            ] {
                assert!(
                    !is_read_only_sql(dialect, blocked),
                    "unquoted backtick on non-backtick dialect must be rejected: {blocked}"
                );
            }
            assert!(is_read_only_sql(dialect, "SELECT '`'"));
        }

        // 3. Additional PostgreSQL / MySQL mutating/admin functions
        for blocked in [
            "SELECT pg_copy_logical_replication_slot('src', 'dst')",
            "SELECT pg_copy_physical_replication_slot('src', 'dst')",
            "SELECT pg_wal_replay_pause()",
            "SELECT pg_wal_replay_resume()",
            "SELECT pg_xlog_replay_pause()",
            "SELECT pg_xlog_replay_resume()",
            "SELECT pg_stat_file('/etc/passwd')",
            "SELECT pg_export_snapshot()",
            "SELECT get_lock('lock_name', 10)",
        ] {
            assert!(
                !is_read_only_sql(&pg, blocked),
                "PostgreSQL admin function must be rejected: {blocked}"
            );
        }
        assert!(!is_read_only_sql(
            &mysql,
            "SELECT GET_LOCK('lock_name', 10)"
        ));
    }
}
