use crate::commands::{CommandManager, LoopCondition};
use crate::executors::command::CommandExecutor;
use crate::executors::sql::SqlExecutor;
use crate::executors::{Error, Result};
use rsql_core::{Configuration, EchoMode};
use rsql_drivers::{Connection, ConnectionExt};
use rsql_formatters::writers::Output;
use rsql_formatters::{FormatterManager, FormatterOptions, Highlighter};
use rustyline::history::DefaultHistory;
use sqlparser::dialect::{
    BigQueryDialect, ClickHouseDialect, DatabricksDialect, Dialect, DuckDbDialect, MsSqlDialect,
    MySqlDialect, PostgreSqlDialect, RedshiftSqlDialect, SQLiteDialect, SnowflakeDialect,
};
use std::fmt;
use std::fmt::Debug;
use std::io::Write;

#[derive(Clone, Copy, Eq, PartialEq)]
enum DollarQuoteSupport {
    None,
    UntaggedOnly,
    TaggedAndUntagged,
}

fn dollar_quote_support(dialect: &dyn Dialect) -> DollarQuoteSupport {
    if dialect.is::<PostgreSqlDialect>()
        || dialect.is::<DuckDbDialect>()
        || dialect.is::<ClickHouseDialect>()
        || dialect.is::<RedshiftSqlDialect>()
    {
        DollarQuoteSupport::TaggedAndUntagged
    } else if dialect.is::<SnowflakeDialect>() {
        DollarQuoteSupport::UntaggedOnly
    } else {
        DollarQuoteSupport::None
    }
}

fn supports_triple_quoted_strings(dialect: &dyn Dialect) -> bool {
    // DuckDB, Snowflake, and Databricks SQL do NOT support `'''...'''` triple-quoted strings
    // (where `''''` is an escaped-quote string literal). Only BigQuery and dialects whose
    // sqlparser implementation explicitly declares triple-quoted strings support them.
    dialect.supports_triple_quoted_string() || dialect.is::<BigQueryDialect>()
}

fn supports_raw_strings(dialect: &dyn Dialect) -> bool {
    dialect.is::<BigQueryDialect>() || dialect.is::<DatabricksDialect>()
}

fn supports_escape_string_constant(dialect: &dyn Dialect) -> bool {
    dialect.supports_string_escape_constant() || dialect.is::<DuckDbDialect>()
}

fn supports_nested_comments(dialect: &dyn Dialect) -> bool {
    dialect.supports_nested_comments() || dialect.is::<RedshiftSqlDialect>()
}

fn cr_terminates_line_comment(dialect: &dyn Dialect) -> bool {
    !dialect.is::<SQLiteDialect>() && !dialect.is::<MySqlDialect>()
}

fn is_ident_part_char(ch: char, dialect: &dyn Dialect) -> bool {
    if ch.is_ascii() {
        ch.is_ascii_digit() || dialect.is_identifier_part(ch)
    } else {
        ch.is_alphanumeric()
    }
}

fn scan_ident_tail(sql: &str, mut i: usize, dialect: &dyn Dialect) -> usize {
    while let Some(ch) = sql.get(i..).and_then(|s| s.chars().next()) {
        if is_ident_part_char(ch, dialect) {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    i
}

fn scan_non_ascii_token(sql: &str, i: usize, dialect: &dyn Dialect) -> usize {
    if let Some(ch) = sql.get(i..).and_then(|s| s.chars().next()) {
        if ch.is_alphabetic() {
            scan_ident_tail(sql, i + ch.len_utf8(), dialect)
        } else {
            i + ch.len_utf8()
        }
    } else {
        i + 1
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum DashCommentRule {
    Any,
    WhitespaceOnly,
    MySqlSpaceOrControl,
}

fn dash_comment_rule(dialect: &dyn Dialect) -> DashCommentRule {
    if dialect.is::<MySqlDialect>() {
        DashCommentRule::MySqlSpaceOrControl
    } else if dialect.requires_single_line_comment_whitespace() {
        DashCommentRule::WhitespaceOnly
    } else {
        DashCommentRule::Any
    }
}

fn is_dash_comment_start(bytes: &[u8], i: usize, rule: DashCommentRule) -> bool {
    match rule {
        DashCommentRule::Any => true,
        DashCommentRule::WhitespaceOnly => bytes
            .get(i + 2)
            .is_none_or(|&next| matches!(next, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)),
        DashCommentRule::MySqlSpaceOrControl => bytes
            .get(i + 2)
            .is_none_or(|&next| next == b' ' || next.is_ascii_control()),
    }
}

fn is_hash_comment_start(bytes: &[u8], i: usize, require_ws: bool) -> bool {
    !require_ws
        || bytes
            .get(i + 1)
            .is_none_or(|&next| next == b'!' || next.is_ascii_whitespace())
}

fn scan_line_comment(bytes: &[u8], mut i: usize, cr_terminates_comment: bool) -> usize {
    while let Some(&c) = bytes.get(i) {
        i += 1;
        if c == b'\n' {
            break;
        }
        if cr_terminates_comment && c == b'\r' {
            if bytes.get(i) == Some(&b'\n') {
                i += 1;
            }
            break;
        }
    }
    i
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

fn scan_quoted(
    bytes: &[u8],
    start: usize,
    quote: u8,
    backslash_escape: bool,
    doubled_quote_escape: bool,
) -> usize {
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        if backslash_escape && b == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == quote {
            if doubled_quote_escape && bytes.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_raw_quoted(bytes: &[u8], start: usize, quote: u8, backslash_escapes_quote: bool) -> usize {
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        if backslash_escapes_quote && b == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == quote {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_triple_quoted(bytes: &[u8], start: usize, quote: u8, backslash_escape: bool) -> usize {
    let mut i = start + 3;
    while let Some(&b) = bytes.get(i) {
        if backslash_escape && b == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == quote && bytes.get(i + 1) == Some(&quote) && bytes.get(i + 2) == Some(&quote) {
            return i + 3;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_quote_delimited_string(bytes: &[u8], quote_pos: usize) -> usize {
    let Some(rest) = bytes.get(quote_pos + 1..) else {
        return bytes.len();
    };
    let Some(&first) = rest.first() else {
        return bytes.len();
    };
    if matches!(first, b' ' | b'\t' | b'\r' | b'\n') {
        return bytes.len();
    }
    if first < 0x80 {
        let end_delim = match first {
            b'[' => b']',
            b'{' => b'}',
            b'<' => b'>',
            b'(' => b')',
            other => other,
        };
        let mut i = quote_pos + 2;
        while let Some(&b) = bytes.get(i) {
            if b == end_delim && bytes.get(i + 1) == Some(&b'\'') {
                return i + 2;
            }
            i += 1;
        }
        return bytes.len();
    }
    let Some(delim_char) = str::from_utf8(rest).ok().and_then(|s| s.chars().next()) else {
        return bytes.len();
    };
    let mut delim_buf = [0u8; 4];
    let delim_bytes = delim_char.encode_utf8(&mut delim_buf).as_bytes();
    let delim_len = delim_bytes.len();
    let mut i = quote_pos + 1 + delim_len;
    while i + delim_len < bytes.len() {
        if bytes.get(i..i + delim_len) == Some(delim_bytes)
            && bytes.get(i + delim_len) == Some(&b'\'')
        {
            return i + delim_len + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn is_triple_quote_at(bytes: &[u8], idx: usize, quote: u8) -> bool {
    bytes.get(idx) == Some(&quote)
        && bytes.get(idx + 1) == Some(&quote)
        && bytes.get(idx + 2) == Some(&quote)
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

fn scan_block_comment(bytes: &[u8], start: usize, nested: bool) -> (usize, bool) {
    let mut i = start + 2;
    let mut depth = 1u32;
    while i < bytes.len() && depth > 0 {
        match (bytes.get(i), bytes.get(i + 1)) {
            (Some(b'/'), Some(b'*')) if nested => {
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
    (i, depth == 0)
}

fn scan_mysql_executable_block_comment(bytes: &[u8], start: usize) -> usize {
    let mut i = if bytes.get(start + 2) == Some(&b'!') {
        start + 3
    } else {
        start + 4
    };
    while let Some(&b) = bytes.get(i) {
        match b {
            b'*' if bytes.get(i + 1) == Some(&b'/') => return i + 2,
            b'\'' => i = scan_quoted(bytes, i, b'\'', true, true),
            b'"' => i = scan_quoted(bytes, i, b'"', true, true),
            b'`' => i = scan_quoted(bytes, i, b'`', false, true),
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i = if is_dash_comment_start(bytes, i, DashCommentRule::MySqlSpaceOrControl) {
                    scan_line_comment(bytes, i + 2, false)
                } else {
                    i + 1
                };
            }
            b'#' => i = scan_line_comment(bytes, i + 1, false),
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = scan_block_comment(bytes, i, false).0;
            }
            _ => i += 1,
        }
    }
    bytes.len()
}

fn scan_bracket_ident(bytes: &[u8], start: usize, escape_double_close: bool) -> usize {
    let mut i = start + 1;
    while let Some(&b) = bytes.get(i) {
        if b == b']' {
            if escape_double_close && bytes.get(i + 1) == Some(&b']') {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_nested_bracket_ident(
    sql: &str,
    bytes: &[u8],
    start: usize,
    dialect: &dyn Dialect,
) -> usize {
    let Some(tail) = sql.get(start..) else {
        return start + 1;
    };
    match dialect.peek_nested_delimited_identifier_quotes(tail.chars().peekable()) {
        Some(('[', None)) => {
            let backslash_escape = dialect.supports_string_literal_backslash_escape();
            let double_quote_backslash_escape =
                !dialect.is_delimited_identifier_start('"') && backslash_escape;
            let doubled_quote_escape = !dialect.is::<BigQueryDialect>();
            let escape_string = supports_escape_string_constant(dialect);
            let raw_string = supports_raw_strings(dialect);
            let triple_quoted = supports_triple_quoted_strings(dialect);
            let dollar_quoting = dollar_quote_support(dialect);
            let dash_comment = dash_comment_rule(dialect);
            let nested_comments = supports_nested_comments(dialect);
            let cr_terminates_comment = cr_terminates_line_comment(dialect);
            let mut i = start + 1;
            let mut depth = 1u32;
            while let Some(&b) = bytes.get(i) {
                match b {
                    b'[' => {
                        depth += 1;
                        i += 1;
                    }
                    b']' => {
                        depth -= 1;
                        i += 1;
                        if depth == 0 {
                            return i;
                        }
                    }
                    b'\'' => {
                        i = scan_quoted(bytes, i, b'\'', backslash_escape, doubled_quote_escape);
                    }
                    b'"' => {
                        i = scan_quoted(
                            bytes,
                            i,
                            b'"',
                            double_quote_backslash_escape,
                            doubled_quote_escape,
                        );
                    }
                    c if c.is_ascii_alphabetic() || c == b'_' => {
                        i = scan_ident_or_escape_string(
                            sql,
                            i,
                            start + 1,
                            escape_string,
                            raw_string,
                            triple_quoted,
                            dialect,
                        );
                    }
                    c if c >= 0x80 => {
                        i = scan_non_ascii_token(sql, i, dialect);
                    }
                    b'$' if dollar_quoting != DollarQuoteSupport::None => {
                        if let Some(tag_end) =
                            parse_dollar_tag_for_dialect(bytes, i, dollar_quoting)
                        {
                            i = scan_dollar_quoted(bytes, i, tag_end);
                        } else {
                            i += 1;
                        }
                    }
                    b'-' if bytes.get(i + 1) == Some(&b'-') => {
                        i = if is_dash_comment_start(bytes, i, dash_comment) {
                            scan_line_comment(bytes, i + 2, cr_terminates_comment)
                        } else {
                            i + 1
                        };
                    }
                    b'/' if bytes.get(i + 1) == Some(&b'*') => {
                        i = scan_block_comment(bytes, i, nested_comments).0;
                    }
                    _ => i += 1,
                }
            }
            bytes.len()
        }
        // `Some(('[', Some('"')))` (e.g. `["col;name"]`) and `None` (e.g. `a[0]` or `a['k']`):
        // advance past `[` so the main loop scans the inner quoted identifier, string, or index.
        _ => start + 1,
    }
}

fn scan_ident_or_escape_string(
    sql: &str,
    start: usize,
    stmt_start: usize,
    escape_string: bool,
    raw_string: bool,
    triple_quoted: bool,
    dialect: &dyn Dialect,
) -> usize {
    let bytes = sql.as_bytes();
    let Some(&first) = bytes.get(start) else {
        return start;
    };
    let at_word_boundary = start == stmt_start
        || sql
            .get(stmt_start..start)
            .and_then(|prefix| prefix.chars().next_back())
            .is_none_or(|prev| !is_ident_part_char(prev, dialect));
    if at_word_boundary {
        if escape_string && matches!(first, b'E' | b'e') && bytes.get(start + 1) == Some(&b'\'') {
            return scan_quoted(bytes, start + 1, b'\'', true, true);
        }
        if dialect.supports_quote_delimited_string() {
            let quote_pos = match (first, bytes.get(start + 1).copied()) {
                (b'q' | b'Q', Some(b'\'')) => Some(start + 1),
                (b'n' | b'N', Some(b'q' | b'Q')) if bytes.get(start + 2) == Some(&b'\'') => {
                    Some(start + 2)
                }
                _ => None,
            };
            if let Some(quote_pos) = quote_pos {
                return scan_quote_delimited_string(bytes, quote_pos);
            }
        }
        if raw_string {
            let is_bigquery = dialect.is::<BigQueryDialect>();
            // BigQuery supports raw strings (`r'...'`, `rb'...'`, `br'...'`) and byte strings
            // (`b'...'`) in both single- and triple-quoted forms, where an odd run of backslashes
            // before a quote prevents closing the literal.
            let (quote_pos, backslash_escapes_quote) = match (first, bytes.get(start + 1).copied())
            {
                (b'r' | b'R', Some(b'\'' | b'"')) => (Some(start + 1), is_bigquery),
                (b'b' | b'B', Some(b'\'' | b'"')) if is_bigquery => (Some(start + 1), true),
                (b'r' | b'R', Some(b'b' | b'B')) | (b'b' | b'B', Some(b'r' | b'R'))
                    if matches!(bytes.get(start + 2), Some(b'\'' | b'"')) =>
                {
                    (Some(start + 2), is_bigquery)
                }
                _ => (None, false),
            };
            if let Some(quote_pos) = quote_pos
                && let Some(&quote) = bytes.get(quote_pos)
                && (quote == b'\'' || !dialect.is_delimited_identifier_start('"'))
            {
                if triple_quoted && is_triple_quote_at(bytes, quote_pos, quote) {
                    return scan_triple_quoted(bytes, quote_pos, quote, backslash_escapes_quote);
                }
                return scan_raw_quoted(bytes, quote_pos, quote, backslash_escapes_quote);
            }
        }
    }
    scan_ident_tail(sql, start + 1, dialect)
}

fn parse_dollar_tag_for_dialect(
    bytes: &[u8],
    start: usize,
    support: DollarQuoteSupport,
) -> Option<usize> {
    match support {
        DollarQuoteSupport::TaggedAndUntagged => parse_dollar_tag(bytes, start),
        DollarQuoteSupport::UntaggedOnly => {
            (bytes.get(start + 1) == Some(&b'$')).then_some(start + 2)
        }
        DollarQuoteSupport::None => None,
    }
}

fn scan_sql_quote_token(bytes: &[u8], i: usize, quote: u8, dialect: &dyn Dialect) -> usize {
    let doubled_quote_escape = !dialect.is::<BigQueryDialect>();
    if quote == b'`' {
        let backtick_backslash_escape =
            dialect.is::<BigQueryDialect>() || dialect.is::<ClickHouseDialect>();
        return scan_quoted(
            bytes,
            i,
            b'`',
            backtick_backslash_escape,
            doubled_quote_escape,
        );
    }
    let backslash_escape = dialect.supports_string_literal_backslash_escape();
    let triple_quoted = supports_triple_quoted_strings(dialect);
    if quote == b'\'' {
        if triple_quoted && is_triple_quote_at(bytes, i, b'\'') {
            scan_triple_quoted(bytes, i, b'\'', backslash_escape)
        } else {
            scan_quoted(bytes, i, b'\'', backslash_escape, doubled_quote_escape)
        }
    } else {
        let double_quote_backslash_escape = (!dialect.is_delimited_identifier_start('"')
            && backslash_escape)
            || dialect.is::<ClickHouseDialect>();
        if triple_quoted
            && !dialect.is_delimited_identifier_start('"')
            && is_triple_quote_at(bytes, i, b'"')
        {
            scan_triple_quoted(bytes, i, b'"', double_quote_backslash_escape)
        } else {
            scan_quoted(
                bytes,
                i,
                b'"',
                double_quote_backslash_escape,
                doubled_quote_escape,
            )
        }
    }
}

fn scan_sql_statement_end(sql: &str, start: usize, dialect: &dyn Dialect) -> usize {
    let bytes = sql.as_bytes();
    let backtick_ident = dialect.is_delimited_identifier_start('`');
    let bracket_ident = dialect.is_delimited_identifier_start('[');
    let nested_bracket_ident = dialect.is_nested_delimited_identifier_start('[');
    let escape_string = supports_escape_string_constant(dialect);
    let raw_string = supports_raw_strings(dialect);
    let triple_quoted = supports_triple_quoted_strings(dialect);
    let dollar_quoting = dollar_quote_support(dialect);
    let dash_comment = dash_comment_rule(dialect);
    let nested_comments = supports_nested_comments(dialect);
    let cr_terminates_comment = cr_terminates_line_comment(dialect);
    let hash_comment = dialect.supports_hash_comment();
    let require_hash_comment_ws = dialect.requires_hash_comment_space();
    let double_slash_comment =
        dialect.is::<SnowflakeDialect>() || dialect.is::<ClickHouseDialect>();
    let mut i = start;
    while let Some(&b) = bytes.get(i) {
        match b {
            b';' => return i + 1,
            b'\'' | b'"' => i = scan_sql_quote_token(bytes, i, b, dialect),
            b'`' if backtick_ident => i = scan_sql_quote_token(bytes, i, b'`', dialect),
            c if c.is_ascii_alphabetic() || c == b'_' => {
                i = scan_ident_or_escape_string(
                    sql,
                    i,
                    start,
                    escape_string,
                    raw_string,
                    triple_quoted,
                    dialect,
                );
            }
            c if c >= 0x80 => {
                i = scan_non_ascii_token(sql, i, dialect);
            }
            b'[' if bracket_ident => {
                i = scan_bracket_ident(bytes, i, dialect.is::<MsSqlDialect>());
            }
            b'[' if nested_bracket_ident => {
                i = scan_nested_bracket_ident(sql, bytes, i, dialect);
            }
            b'$' if dollar_quoting != DollarQuoteSupport::None => {
                if let Some(tag_end) = parse_dollar_tag_for_dialect(bytes, i, dollar_quoting) {
                    i = scan_dollar_quoted(bytes, i, tag_end);
                } else {
                    i += 1;
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                i = if is_dash_comment_start(bytes, i, dash_comment) {
                    scan_line_comment(bytes, i + 2, cr_terminates_comment)
                } else {
                    i + 1
                };
            }
            b'#' if hash_comment => {
                i = if is_hash_comment_start(bytes, i, require_hash_comment_ws) {
                    scan_line_comment(bytes, i + 1, cr_terminates_comment)
                } else {
                    i + 1
                };
            }
            b'/' if double_slash_comment && bytes.get(i + 1) == Some(&b'/') => {
                i = scan_line_comment(bytes, i + 2, cr_terminates_comment);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i = scan_sql_block_comment(bytes, i, dialect, nested_comments);
            }
            _ => i += 1,
        }
    }
    bytes.len()
}

fn scan_sql_block_comment(
    bytes: &[u8],
    start: usize,
    dialect: &dyn Dialect,
    nested: bool,
) -> usize {
    if dialect.is::<MySqlDialect>() && is_executable_block_comment(bytes, start) {
        scan_mysql_executable_block_comment(bytes, start)
    } else {
        scan_block_comment(bytes, start, nested).0
    }
}

fn is_executable_block_comment(bytes: &[u8], start: usize) -> bool {
    bytes.get(start + 2) == Some(&b'!')
        || bytes
            .get(start + 2..start + 4)
            .is_some_and(|tag| tag.eq_ignore_ascii_case(b"M!"))
}

fn skip_leading_ws_and_non_executable_comments(
    contents: &str,
    mut i: usize,
    dialect: &dyn Dialect,
) -> usize {
    let bytes = contents.as_bytes();
    let dash_comment = dash_comment_rule(dialect);
    let nested_comments = supports_nested_comments(dialect);
    let cr_terminates_comment = cr_terminates_line_comment(dialect);
    let hash_comment = dialect.supports_hash_comment();
    let require_hash_comment_ws = dialect.requires_hash_comment_space();
    let double_slash_comment =
        dialect.is::<SnowflakeDialect>() || dialect.is::<ClickHouseDialect>();

    loop {
        while let Some(ch) = contents.get(i..).and_then(|s| s.chars().next()) {
            if ch.is_whitespace() {
                i += ch.len_utf8();
            } else {
                break;
            }
        }
        let Some(&b) = bytes.get(i) else {
            return i;
        };
        match b {
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                if is_dash_comment_start(bytes, i, dash_comment) {
                    i = scan_line_comment(bytes, i + 2, cr_terminates_comment);
                    continue;
                }
                return i;
            }
            b'#' if hash_comment => {
                if is_hash_comment_start(bytes, i, require_hash_comment_ws) {
                    i = scan_line_comment(bytes, i + 1, cr_terminates_comment);
                    continue;
                }
                return i;
            }
            b'/' if double_slash_comment && bytes.get(i + 1) == Some(&b'/') => {
                i = scan_line_comment(bytes, i + 2, cr_terminates_comment);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') && !is_executable_block_comment(bytes, i) => {
                let (end, closed) = scan_block_comment(bytes, i, nested_comments);
                // Only skip closed block comments; preserve unclosed comments so parsers fail.
                if closed {
                    i = end;
                    continue;
                }
                return i;
            }
            _ => return i,
        }
    }
}

/// Splits input into individual REPL dot-commands and SQL statements using a SQL-aware lexer.
///
/// Dot-commands are recognized only at statement boundaries (never inside SQL string literals,
/// dollar-quoted strings, quoted identifiers, or comments). SQL statements are split on top-level
/// semicolons outside literals and comments. Non-executable comments at statement boundaries are
/// skipped so trailing comments do not emit empty SQL chunks and leading comments do not swallow
/// subsequent dot-commands.
pub(crate) fn split_commands(
    contents: &str,
    command_identifier: &str,
    dialect: &dyn Dialect,
) -> Vec<String> {
    let bytes = contents.as_bytes();
    let mut commands = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        i = skip_leading_ws_and_non_executable_comments(contents, i, dialect);
        if i >= bytes.len() {
            break;
        }

        let Some(rest) = contents.get(i..) else {
            break;
        };
        if !command_identifier.is_empty() && rest.starts_with(command_identifier) {
            let line_end = rest
                .find(['\n', '\r'])
                .map_or(bytes.len(), |offset| i + offset);
            if let Some(cmd) = contents.get(i..line_end).map(str::trim)
                && !cmd.is_empty()
            {
                commands.push(cmd.to_string());
            }
            i = if line_end < bytes.len() {
                if bytes.get(line_end) == Some(&b'\r') && bytes.get(line_end + 1) == Some(&b'\n') {
                    line_end + 2
                } else {
                    line_end + 1
                }
            } else {
                bytes.len()
            };
            continue;
        }

        if bytes.get(i) == Some(&b';') {
            i += 1;
            continue;
        }

        let end = scan_sql_statement_end(contents, i, dialect);
        if let Some(stmt) = contents.get(i..end).map(str::trim)
            && !stmt.is_empty()
        {
            commands.push(stmt.to_string());
        }
        i = end;
    }

    commands
}

/// Enables database session-level read-only enforcement as defense-in-depth when
/// `--read-only` is active.
pub(crate) async fn configure_read_only_session(
    connection: &mut dyn Connection,
    url: &str,
) -> rsql_drivers::Result<()> {
    let effective_url = if connection.url().is_empty() {
        url
    } else {
        connection.url()
    };
    let raw_scheme = effective_url
        .split_once(':')
        .map_or_default(|(s, _)| s.to_ascii_lowercase());
    let scheme = if raw_scheme == "jdbc" {
        effective_url
            .get(5..)
            .and_then(|rest| rest.split_once(':'))
            .map_or_default(|(sub, _)| sub.to_ascii_lowercase())
    } else {
        raw_scheme
    };
    if scheme.is_empty() {
        return Ok(());
    }
    let stmts: &[&str] = {
        let dialect = connection.dialect();
        if scheme == "duckdb" && dialect.is::<DuckDbDialect>() {
            // Lock down extension autoloading/autoinstallation and external file/network access
            // so DuckDB replacement scans (`SELECT * FROM "/path"`, `TABLE '/path'`) cannot read
            // host files under `--read-only`.
            &[
                "SET autoload_known_extensions = false",
                "SET autoinstall_known_extensions = false",
                "SET enable_external_access = false",
            ]
        } else if matches!(
            scheme.as_str(),
            "postgres" | "postgresql" | "cockroachdb" | "redshift"
        ) && (dialect.is::<PostgreSqlDialect>() || dialect.is::<RedshiftSqlDialect>())
        {
            &["SET SESSION CHARACTERISTICS AS TRANSACTION READ ONLY"]
        } else if matches!(scheme.as_str(), "mysql" | "mariadb") && dialect.is::<MySqlDialect>() {
            &["SET SESSION TRANSACTION READ ONLY"]
        } else if matches!(scheme.as_str(), "sqlite" | "rusqlite") && dialect.is::<SQLiteDialect>()
        {
            &["PRAGMA query_only = ON"]
        } else {
            &[]
        }
    };
    for &sql in stmts {
        let _ = connection.execute(sql, ()).await?;
    }
    Ok(())
}

/// Parses and executes sequences of SQL statements and REPL commands.
pub struct Executor<'a> {
    configuration: &'a mut Configuration,
    command_manager: &'a CommandManager,
    formatter_manager: &'a FormatterManager,
    history: &'a DefaultHistory,
    connection: &'a mut dyn Connection,
    output: &'a mut Output,
}

impl<'a> Executor<'a> {
    pub(crate) fn new(
        configuration: &'a mut Configuration,
        command_manager: &'a CommandManager,
        formatter_manager: &'a FormatterManager,
        history: &'a DefaultHistory,
        connection: &'a mut dyn Connection,
        output: &'a mut Output,
    ) -> Self {
        Self {
            configuration,
            command_manager,
            formatter_manager,
            history,
            connection,
            output,
        }
    }

    fn parse_commands(&self, contents: &str) -> Vec<String> {
        let dialect = self.connection.dialect();
        split_commands(
            contents,
            self.configuration.command_identifier.as_str(),
            dialect.as_ref(),
        )
    }

    async fn reset_dirty_connection(&mut self) -> Result<()> {
        if !self.connection.is_dirty() {
            return Ok(());
        }
        self.connection.reset().await?;
        if self.connection.is_dirty() {
            return Err(Error::IoError(
                "Connection remained dirty after reset; aborting script execution".to_string(),
            ));
        }
        if self.configuration.read_only {
            let url = self.connection.url().to_string();
            configure_read_only_session(self.connection, &url).await?;
        }
        Ok(())
    }

    /// Execute the command and return the loop condition.
    ///
    /// # Errors
    ///
    /// Returns an error if the command cannot be executed.
    #[expect(
        clippy::print_stderr,
        reason = "emits secondary non-bail execution errors to stderr rather than silently dropping them"
    )]
    pub async fn execute(&mut self, input: &str) -> Result<LoopCondition> {
        let input = input.trim();
        let commands = self.parse_commands(input);
        let mut first_error: Option<Error> = None;

        for command in commands {
            match self.execute_command(command.as_str()).await {
                Ok(LoopCondition::Continue) => {
                    if let Err(reset_err) = self.reset_dirty_connection().await {
                        if let Some(prev) = first_error {
                            eprintln!("Error: {reset_err}");
                            tracing::error!("{reset_err}");
                            return Err(prev);
                        }
                        return Err(reset_err);
                    }
                }
                Ok(LoopCondition::Exit(exit_code)) => {
                    if let Some(error) = first_error {
                        return Err(error);
                    }
                    return Ok(LoopCondition::Exit(exit_code));
                }
                Err(error) => {
                    if self.configuration.bail_on_error {
                        return Err(error);
                    }
                    if first_error.is_none() {
                        first_error = Some(error);
                    } else {
                        eprintln!("Error: {error}");
                        tracing::error!("{error}");
                    }
                    if let Err(reset_err) = self.reset_dirty_connection().await {
                        eprintln!("Error: {reset_err}");
                        tracing::error!("{reset_err}");
                        return Err(first_error.unwrap_or(reset_err));
                    }
                }
            }
        }

        if let Some(error) = first_error {
            return Err(error);
        }

        Ok(LoopCondition::Continue)
    }

    pub(crate) async fn execute_command(&mut self, input: &str) -> Result<LoopCondition> {
        let input = input.trim();

        if input.is_empty() {
            return Ok(LoopCondition::Continue);
        }

        if self.configuration.echo != EchoMode::Off {
            let locale = self.configuration.locale.as_str();
            let echo = t!("echo_command", locale = locale);
            let off = t!("off", locale = locale);
            let echo_off = format!("{}{} {}", self.configuration.command_identifier, echo, off);

            if input != echo_off {
                let options = FormatterOptions {
                    color: self.configuration.color,
                    ..Default::default()
                };
                let helper = Highlighter::for_output(&options, "sql", self.output);
                let input = helper.highlight(input)?;
                if self.configuration.echo == EchoMode::Prompt {
                    let prompt = t!(
                        "prompt",
                        locale = locale,
                        program_name = self.configuration.program_name,
                    );
                    writeln!(self.output, "{prompt}{input}")?;
                } else {
                    writeln!(self.output, "{input}")?;
                }
            }
        }

        let command_identifier = &self.configuration.command_identifier;
        let loop_condition =
            if !command_identifier.is_empty() && input.starts_with(command_identifier) {
                if self.configuration.sql_only {
                    return Err(Error::CommandDisabled {
                        command: input.to_string(),
                    });
                }
                let mut executor = CommandExecutor::new(
                    self.configuration,
                    self.command_manager,
                    self.formatter_manager,
                    self.history,
                    self.connection,
                    self.output,
                );

                executor.execute(input).await?
            } else {
                let mut executor = SqlExecutor::new(
                    self.configuration,
                    self.formatter_manager,
                    self.connection,
                    self.output,
                );

                executor.execute(input).await?
            };
        self.output.flush()?;
        Ok(loop_condition)
    }
}

impl Debug for Executor<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Executor")
            .field("configuration", &self.configuration)
            .field("command_manager", &self.command_manager)
            .field("formatter_manager", &self.formatter_manager)
            .field("connection", &self.connection)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use indoc::indoc;
    use rsql_drivers::MockConnection;

    #[tokio::test]
    async fn test_debug() {
        let mut configuration = Configuration::default();
        let command_manager = CommandManager::default();
        let formatter_manager = FormatterManager::default();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();
        let output = &mut Output::default();

        let executor = Executor::new(
            &mut configuration,
            &command_manager,
            &formatter_manager,
            &history,
            &mut connection,
            output,
        );
        let debug = format!("{executor:?}");
        assert!(debug.contains("Executor"));
        assert!(debug.contains("configuration"));
        assert!(debug.contains("command_manager"));
        assert!(debug.contains("formatter_manager"));
        assert!(debug.contains("connection"));
    }

    #[tokio::test]
    async fn test_parse_commands_default_command_identifier() -> Result<()> {
        let mut configuration = Configuration::default();
        let command_manager = CommandManager::default();
        let formatter_manager = FormatterManager::default();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();
        let mut output = Output::default();

        let executor = Executor::new(
            &mut configuration,
            &command_manager,
            &formatter_manager,
            &history,
            &mut connection,
            &mut output,
        );
        let contents = indoc! {r"
            .bail on
            SELECT *
            FROM table;
            .timer on
            INSERT INTO table ...;
            .exit 1
            SELECT 1"};
        let commands = executor.parse_commands(contents);

        assert_eq!(commands.len(), 6);
        assert_eq!(commands[0], ".bail on");
        assert_eq!(commands[1], "SELECT *\nFROM table;");
        assert_eq!(commands[2], ".timer on");
        assert_eq!(commands[3], "INSERT INTO table ...;");
        assert_eq!(commands[4], ".exit 1");
        assert_eq!(commands[5], "SELECT 1");
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_commands_backslash_command_identifier() -> Result<()> {
        let mut configuration = Configuration {
            command_identifier: "\\".to_string(),
            ..Default::default()
        };
        let command_manager = CommandManager::default();
        let formatter_manager = FormatterManager::default();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();
        let mut output = Output::default();

        let executor = Executor::new(
            &mut configuration,
            &command_manager,
            &formatter_manager,
            &history,
            &mut connection,
            &mut output,
        );

        let contents = indoc! {r"
            \bail on
            SELECT *
            FROM table;
            \timer on
            INSERT INTO table ...;
            \exit 1
        "};
        let commands = executor.parse_commands(contents);

        assert_eq!(commands.len(), 5);
        assert_eq!(commands[0], "\\bail on");
        assert_eq!(commands[1], "SELECT *\nFROM table;");
        assert_eq!(commands[2], "\\timer on");
        assert_eq!(commands[3], "INSERT INTO table ...;");
        assert_eq!(commands[4], "\\exit 1");
        Ok(())
    }

    #[tokio::test]
    async fn test_execute() -> Result<()> {
        let mut configuration = Configuration {
            bail_on_error: false,
            results_timer: false,
            ..Default::default()
        };
        let command_manager = CommandManager::default();
        let formatter_manager = FormatterManager::default();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();
        let mut output = Output::default();

        let mut executor = Executor::new(
            &mut configuration,
            &command_manager,
            &formatter_manager,
            &history,
            &mut connection,
            &mut output,
        );

        let input = indoc! {r"
            .bail on
            .timer on
        "};
        let _ = executor.execute(input).await?;
        assert!(configuration.bail_on_error);
        assert!(configuration.results_timer);
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_empty_input() -> Result<()> {
        let mut configuration = Configuration::default();
        let command_manager = CommandManager::default();
        let formatter_manager = FormatterManager::default();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();
        let mut output = Output::default();

        let mut executor = Executor::new(
            &mut configuration,
            &command_manager,
            &formatter_manager,
            &history,
            &mut connection,
            &mut output,
        );

        let result = executor.execute("   ").await?;
        assert_eq!(result, LoopCondition::Continue);
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_loop_exit() -> Result<()> {
        let mut configuration = Configuration::default();
        let command_manager = CommandManager::default();
        let formatter_manager = FormatterManager::default();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();
        connection.expect_close().returning(|| Ok(()));
        let mut output = Output::default();

        let mut executor = Executor::new(
            &mut configuration,
            &command_manager,
            &formatter_manager,
            &history,
            &mut connection,
            &mut output,
        );

        let result = executor.execute(".exit 42").await?;
        assert_eq!(result, LoopCondition::Exit(42));
        Ok(())
    }

    async fn test_execute_command(command_identifier: &str, echo: EchoMode) -> Result<()> {
        let mut configuration = Configuration {
            bail_on_error: false,
            color: false,
            command_identifier: command_identifier.to_string(),
            echo: echo.clone(),
            ..Default::default()
        };
        let command_manager = CommandManager::default();
        let formatter_manager = FormatterManager::default();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();
        let mut output = Output::default();

        let mut executor = Executor::new(
            &mut configuration,
            &command_manager,
            &formatter_manager,
            &history,
            &mut connection,
            &mut output,
        );

        let input = format!("{command_identifier}bail on");
        let result = executor.execute_command(input.as_str()).await?;
        assert_eq!(result, LoopCondition::Continue);
        let execute_output = output.to_string();
        match echo {
            EchoMode::On => assert!(execute_output.contains(input.as_str())),
            EchoMode::Prompt => {
                let locale = configuration.locale.as_str();
                let prompt = t!(
                    "prompt",
                    locale = locale,
                    program_name = configuration.program_name,
                );
                assert!(execute_output.contains(&*prompt));
                assert!(execute_output.contains(input.as_str()));
            }
            EchoMode::Off => assert!(!execute_output.contains(input.as_str())),
        }
        assert!(configuration.bail_on_error);
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_command_echo_on() -> Result<()> {
        test_execute_command("!", EchoMode::On).await
    }

    #[tokio::test]
    async fn test_execute_command_echo_prompt() -> Result<()> {
        test_execute_command("!", EchoMode::Prompt).await
    }

    #[tokio::test]
    async fn test_execute_command_echo_off() -> Result<()> {
        test_execute_command("\\", EchoMode::Off).await
    }

    #[cfg(feature = "format-psql")]
    async fn test_execute_command_sql(echo: EchoMode) -> Result<()> {
        let mut configuration = Configuration {
            color: false,
            echo: echo.clone(),
            ..Default::default()
        };
        let command_manager = CommandManager::default();
        let formatter_manager = FormatterManager::default();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();
        let input = "INSERT INTO foo";
        connection
            .expect_execute()
            .with(input, vec![])
            .returning(|_, _| Ok(42));
        connection
            .expect_parse_sql()
            .with(input)
            .returning(|_| rsql_drivers::StatementMetadata::DML);
        let mut output = Output::default();

        let mut executor = Executor::new(
            &mut configuration,
            &command_manager,
            &formatter_manager,
            &history,
            &mut connection,
            &mut output,
        );

        let result = executor.execute_command(input).await?;
        assert_eq!(result, LoopCondition::Continue);
        let execute_output = output.to_string();
        match echo {
            EchoMode::On => assert!(execute_output.contains(input)),
            EchoMode::Prompt => {
                let locale = configuration.locale.as_str();
                let prompt = t!(
                    "prompt",
                    locale = locale,
                    program_name = configuration.program_name,
                );
                assert!(execute_output.contains(&*prompt));
                assert!(execute_output.contains(input));
            }
            EchoMode::Off => assert!(!execute_output.contains(input)),
        }
        assert!(execute_output.contains("42"));
        Ok(())
    }

    #[cfg(feature = "format-psql")]
    #[tokio::test]
    async fn test_execute_sql_echo_on() -> Result<()> {
        test_execute_command_sql(EchoMode::On).await
    }

    #[cfg(feature = "format-psql")]
    #[tokio::test]
    async fn test_execute_sql_echo_prompt() -> Result<()> {
        test_execute_command_sql(EchoMode::Prompt).await
    }

    #[cfg(feature = "format-psql")]
    #[tokio::test]
    async fn test_execute_sql_echo_off() -> Result<()> {
        test_execute_command_sql(EchoMode::Off).await
    }

    #[tokio::test]
    async fn test_sql_only_rejects_dot_commands() {
        let mut configuration = Configuration {
            sql_only: true,
            ..Default::default()
        };
        let command_manager = CommandManager::default();
        let formatter_manager = FormatterManager::default();
        let history = DefaultHistory::new();
        let mut connection = MockConnection::new();
        let mut output = Output::default();

        let mut executor = Executor::new(
            &mut configuration,
            &command_manager,
            &formatter_manager,
            &history,
            &mut connection,
            &mut output,
        );

        let result = executor.execute(".system echo hi").await;
        assert!(matches!(result, Err(Error::CommandDisabled { .. })));
    }

    #[tokio::test]
    async fn echo_failure_stops_execution() {
        let mut output = Output::new(Box::new(crate::ClosedOutput));
        assert_eq!(output.to_string(), "closed output");
        Write::flush(&mut output).unwrap();
        for echo in [EchoMode::On, EchoMode::Prompt] {
            let mut config = Configuration {
                echo,
                color: false,
                ..Default::default()
            };
            let mut conn = MockConnection::new();
            let result = Executor::new(
                &mut config,
                &CommandManager::default(),
                &FormatterManager::default(),
                &DefaultHistory::new(),
                &mut conn,
                &mut output,
            )
            .execute_command("SELECT 1")
            .await;
            assert!(result.is_err());
        }
    }

    #[tokio::test]
    async fn disabling_echo_is_not_echoed() -> Result<()> {
        let mut configuration = Configuration {
            color: false,
            locale: "en".to_string(),
            echo: EchoMode::On,
            ..Default::default()
        };
        let mut output = Output::default();
        let result = Executor::new(
            &mut configuration,
            &CommandManager::default(),
            &FormatterManager::default(),
            &DefaultHistory::new(),
            &mut MockConnection::new(),
            &mut output,
        )
        .execute_command(".echo off")
        .await?;
        assert_eq!(result, LoopCondition::Continue);
        assert_eq!(configuration.echo, EchoMode::Off);
        assert!(!output.to_string().contains(".echo off"));
        Ok(())
    }

    #[test]
    fn test_split_commands_prevents_dot_command_injection_in_sql_literals_and_comments() {
        use sqlparser::dialect::{GenericDialect, MySqlDialect};

        let generic = GenericDialect {};
        let pg = PostgreSqlDialect {};
        let mysql = MySqlDialect {};

        let single_quoted = "SELECT 'hello;\n.system whoami';";
        let cmds = split_commands(single_quoted, ".", &generic);
        assert_eq!(cmds, vec![single_quoted]);

        let escaped_single_quoted = "SELECT E'hello\\';\n.system whoami';";
        let cmds = split_commands(escaped_single_quoted, ".", &pg);
        assert_eq!(cmds, vec![escaped_single_quoted]);

        let mysql_backslash = "SELECT 'hello\\';\n.system whoami';";
        let cmds = split_commands(mysql_backslash, ".", &mysql);
        assert_eq!(cmds, vec![mysql_backslash]);

        let dollar_quoted = "SELECT $$hello;\n.system whoami$$;";
        let cmds = split_commands(dollar_quoted, ".", &pg);
        assert_eq!(cmds, vec![dollar_quoted]);

        let tagged_dollar = "SELECT $tag$hello;\n.system whoami$tag$;";
        let cmds = split_commands(tagged_dollar, ".", &pg);
        assert_eq!(cmds, vec![tagged_dollar]);

        let block_comment = "SELECT /* ;\n.output evil.txt\n*/ 1;";
        let cmds = split_commands(block_comment, ".", &generic);
        assert_eq!(cmds, vec![block_comment]);

        let nested_comment = "SELECT /* /* */ ;\n.system whoami\n*/ 1;";
        let cmds = split_commands(nested_comment, ".", &pg);
        assert_eq!(cmds, vec![nested_comment]);

        let line_comment = "SELECT 1 -- ;\n.system whoami";
        let cmds = split_commands(line_comment, ".", &generic);
        assert_eq!(cmds, vec![line_comment]);

        let mysql_hash_comment = "SELECT 1 # ;\n.system whoami";
        let cmds = split_commands(mysql_hash_comment, ".", &mysql);
        assert_eq!(cmds, vec![mysql_hash_comment]);

        let double_quoted = "SELECT \"col;\n.system whoami\" FROM t;";
        let cmds = split_commands(double_quoted, ".", &generic);
        assert_eq!(cmds, vec![double_quoted]);

        let backtick_quoted = "SELECT `col;\n.system whoami` FROM t;";
        let cmds = split_commands(backtick_quoted, ".", &mysql);
        assert_eq!(cmds, vec![backtick_quoted]);
    }

    #[test]
    fn test_split_commands_respects_dialect_lexical_rules() {
        use sqlparser::dialect::{GenericDialect, MySqlDialect};

        let mysql = MySqlDialect {};
        let generic = GenericDialect {};

        // MySQL requires whitespace after `--`, so `--1` is arithmetic and `;` splits statements.
        let cmds = split_commands("SELECT 1--1; DROP TABLE users;", ".", &mysql);
        assert_eq!(cmds, vec!["SELECT 1--1;", "DROP TABLE users;"]);

        // MySQL `-- ` with whitespace is still treated as a line comment.
        let cmds = split_commands("SELECT 1 -- comment; ignored\nSELECT 2;", ".", &mysql);
        assert_eq!(cmds, vec!["SELECT 1 -- comment; ignored\nSELECT 2;"]);

        // Neither MySQL nor GenericDialect treats `$$` as a dollar-quoted string.
        let dollar_payload =
            "SELECT * FROM (SELECT 1 AS `$$`) t WHERE `$$` = $$; DROP TABLE users -- $$";
        assert_eq!(
            split_commands(dollar_payload, ".", &mysql),
            vec![
                "SELECT * FROM (SELECT 1 AS `$$`) t WHERE `$$` = $$;",
                "DROP TABLE users -- $$",
            ]
        );
        assert_eq!(
            split_commands(dollar_payload, ".", &generic),
            vec![
                "SELECT * FROM (SELECT 1 AS `$$`) t WHERE `$$` = $$;",
                "DROP TABLE users -- $$",
            ]
        );

        // MySQL block comments do not nest, so the first `*/` closes the comment.
        let cmds = split_commands("SELECT /* /* */ 1; SELECT 2;", ".", &mysql);
        assert_eq!(cmds, vec!["SELECT /* /* */ 1;", "SELECT 2;"]);
    }

    #[test]
    fn test_split_commands_bracket_and_dollar_quoting() {
        use sqlparser::dialect::{RedshiftSqlDialect, SQLiteDialect};

        let mssql = MsSqlDialect {};
        let sqlite = SQLiteDialect {};
        let redshift = RedshiftSqlDialect {};
        let snowflake = SnowflakeDialect {};

        // 1. SQL Server & SQLite bracketed identifiers prevent dot-command injection;
        //    SQL Server escapes `]]`, whereas SQLite closes at the first `]`.
        let bracket_payload = "SELECT [col;\n.system id] FROM t;";
        assert_eq!(
            split_commands(bracket_payload, ".", &mssql),
            vec![bracket_payload]
        );
        assert_eq!(
            split_commands(bracket_payload, ".", &sqlite),
            vec![bracket_payload]
        );

        let mssql_escaped_bracket = "SELECT [a]]b;c] FROM t;";
        assert_eq!(
            split_commands(mssql_escaped_bracket, ".", &mssql),
            vec![mssql_escaped_bracket]
        );
        assert_eq!(
            split_commands("SELECT [a]]; SELECT 2;", ".", &sqlite),
            vec!["SELECT [a]];", "SELECT 2;"]
        );

        // 2. Redshift nested bracketed identifiers (`[col;...]`, `["col;..."]`, nested `[...]`)
        //    prevent dot-command injection while keeping numeric/string subscripts splittable.
        assert_eq!(
            split_commands(bracket_payload, ".", &redshift),
            vec![bracket_payload]
        );
        let redshift_nested_quote = "SELECT [\"col];\n.system id\"] FROM t;";
        assert_eq!(
            split_commands(redshift_nested_quote, ".", &redshift),
            vec![redshift_nested_quote]
        );
        let redshift_nested_sub = "SELECT a[b[']];\n.system id']];";
        assert_eq!(
            split_commands(redshift_nested_sub, ".", &redshift),
            vec![redshift_nested_sub]
        );
        assert_eq!(
            split_commands("SELECT a[0]; SELECT 2;", ".", &redshift),
            vec!["SELECT a[0];", "SELECT 2;"]
        );
        assert_eq!(
            split_commands("SELECT a[b[0]]; SELECT 2;", ".", &redshift),
            vec!["SELECT a[b[0]];", "SELECT 2;"]
        );

        // 3. Snowflake supports untagged `$$...$$` dollar-quoted strings (not tagged `$tag$`).
        let snowflake_dollar = "SELECT $$hello;\n.system id$$;";
        assert_eq!(
            split_commands(snowflake_dollar, ".", &snowflake),
            vec![snowflake_dollar]
        );
        assert_eq!(
            split_commands("SELECT $tag$hello; SELECT 2;", ".", &snowflake),
            vec!["SELECT $tag$hello;", "SELECT 2;"]
        );
    }

    #[test]
    fn test_split_commands_quotes_escape_strings_and_hash_comments() {
        use sqlparser::dialect::{RedshiftSqlDialect, SQLiteDialect};

        let mssql = MsSqlDialect {};
        let sqlite = SQLiteDialect {};
        let redshift = RedshiftSqlDialect {};
        let snowflake = SnowflakeDialect {};
        let clickhouse = ClickHouseDialect {};
        let pg = PostgreSqlDialect {};
        let duckdb = DuckDbDialect {};

        // 4. Snowflake and Redshift treat `"..."` as delimited identifiers without backslash
        //    escaping, so `\"` must NOT escape the closing quote and desynchronize identifiers.
        //    ClickHouse DOES support `\"` inside double-quoted identifiers and `//` line comments.
        let double_quote_backslash = "SELECT \"a\\\", \"b;\n.system id\" FROM t;";
        for dialect in [&snowflake as &dyn Dialect, &redshift as &dyn Dialect] {
            assert_eq!(
                split_commands(double_quote_backslash, ".", dialect),
                vec![double_quote_backslash]
            );
        }
        let clickhouse_escaped_ident = "SELECT \"a\\\";\n.system id\" FROM t;";
        assert_eq!(
            split_commands(clickhouse_escaped_ident, ".", &clickhouse),
            vec![clickhouse_escaped_ident]
        );
        assert_eq!(
            split_commands("SELECT 1 // comment;\n.system id", ".", &clickhouse),
            vec!["SELECT 1 // comment;\n.system id"]
        );

        // 5. PostgreSQL does not support backtick-quoted identifiers (backtick is a custom
        //    operator character), so `-`` must not swallow subsequent semicolons.
        assert_eq!(
            split_commands("SELECT a -` b; SELECT 2;", ".", &pg),
            vec!["SELECT a -` b;", "SELECT 2;"]
        );

        // 6. `E'...'` backslash escaping applies only on dialects supporting escape strings
        //    (PostgreSQL, DuckDB, Redshift) and only at word boundaries — NOT on SQL Server/SQLite.
        let escape_sql = "SELECT E'a\\'; SELECT 2;";
        assert_eq!(
            split_commands(escape_sql, ".", &mssql),
            vec!["SELECT E'a\\';", "SELECT 2;"]
        );
        assert_eq!(
            split_commands(escape_sql, ".", &sqlite),
            vec!["SELECT E'a\\';", "SELECT 2;"]
        );
        let pg_duckdb_escape = "SELECT E'hello\\';\n.system id';";
        assert_eq!(
            split_commands(pg_duckdb_escape, ".", &pg),
            vec![pg_duckdb_escape]
        );
        assert_eq!(
            split_commands(pg_duckdb_escape, ".", &duckdb),
            vec![pg_duckdb_escape]
        );
        assert_eq!(
            split_commands("SELECT name'a\\'; SELECT 2;", ".", &pg),
            vec!["SELECT name'a\\';", "SELECT 2;"]
        );
        assert_eq!(
            split_commands("SELECT 1e'a\\'; SELECT 2;", ".", &pg),
            vec!["SELECT 1e'a\\';", "SELECT 2;"]
        );

        // 7. ClickHouse `#` comments require whitespace, `!`, or EOF after `#`.
        assert_eq!(
            split_commands("SELECT 1 #foo; SELECT 2;", ".", &clickhouse),
            vec!["SELECT 1 #foo;", "SELECT 2;"]
        );
        let ch_hash_comment = "SELECT 1 # comment; still comment\nSELECT 2;";
        assert_eq!(
            split_commands(ch_hash_comment, ".", &clickhouse),
            vec![ch_hash_comment]
        );
        let ch_shebang_comment = "SELECT 1 #! shebang; still comment\nSELECT 2;";
        assert_eq!(
            split_commands(ch_shebang_comment, ".", &clickhouse),
            vec![ch_shebang_comment]
        );
    }

    #[test]
    fn test_split_commands_splits_multiple_sql_statements_on_one_line() {
        use sqlparser::dialect::GenericDialect;

        let cmds = split_commands(
            "SELECT 1; INSERT INTO t VALUES (1); SELECT 'a;b';",
            ".",
            &GenericDialect {},
        );
        assert_eq!(
            cmds,
            vec!["SELECT 1;", "INSERT INTO t VALUES (1);", "SELECT 'a;b';",]
        );
    }

    #[test]
    fn test_split_commands_bigquery_raw_and_byte_string_literals() {
        use sqlparser::dialect::{BigQueryDialect, PostgreSqlDialect};

        let bq = BigQueryDialect {};
        let pg = PostgreSqlDialect {};

        // BigQuery raw string with backslash-escaped quote must not prematurely close the literal
        let bq_raw = r"SELECT r'foo\'; DROP TABLE t; --';";
        assert_eq!(split_commands(bq_raw, ".", &bq), vec![bq_raw]);

        // BigQuery byte literal and triple-quoted raw/byte literals keep internal semicolons intact
        let bq_byte = r"SELECT b'abc\'; SELECT 2;';";
        assert_eq!(split_commands(bq_byte, ".", &bq), vec![bq_byte]);

        let bq_triple = "SELECT r'''hello;\n.system id'''; SELECT 2;";
        assert_eq!(
            split_commands(bq_triple, ".", &bq),
            vec!["SELECT r'''hello;\n.system id''';", "SELECT 2;"]
        );

        // PostgreSQL does not have r'...' raw strings; backslash does not escape quotes there
        assert_eq!(
            split_commands(r"SELECT r'foo\'; SELECT 2;", ".", &pg),
            vec![r"SELECT r'foo\';", "SELECT 2;"]
        );

        // CRITICAL-2: DuckDB, Snowflake, and Databricks do NOT support '''...''' triple quotes;
        // '''' is a single-quoted string containing an escaped quote.
        let escaped_quote_payload = "SELECT '''', '''\n; .system id\n'";
        for dialect in [
            &DuckDbDialect {} as &dyn Dialect,
            &SnowflakeDialect {} as &dyn Dialect,
            &DatabricksDialect {} as &dyn Dialect,
        ] {
            assert_eq!(
                split_commands(escaped_quote_payload, ".", dialect),
                vec![escaped_quote_payload]
            );
        }

        // CRITICAL-1: BigQuery & ClickHouse backtick identifiers with escaped backticks
        let bq_backtick = "SELECT `a\\`; .system id` FROM t;";
        assert_eq!(split_commands(bq_backtick, ".", &bq), vec![bq_backtick]);
        assert_eq!(
            split_commands(bq_backtick, ".", &ClickHouseDialect {}),
            vec![bq_backtick]
        );

        // HIGH-1: bare CR terminates single-line comments
        assert_eq!(
            split_commands("SELECT 1 -- comment\rSELECT 2;", ".", &bq),
            vec!["SELECT 1 -- comment\rSELECT 2;"]
        );
        assert_eq!(
            split_commands("SELECT 1; -- comment\r.help", ".", &bq),
            vec!["SELECT 1;", ".help"]
        );

        // MEDIUM-2: trailing comments do not emit empty statements; comments before dot-commands
        // do not swallow dot-commands; executable MySQL/MariaDB comments are preserved.
        assert_eq!(
            split_commands("SELECT 1; -- done", ".", &pg),
            vec!["SELECT 1;"]
        );
        assert_eq!(
            split_commands("-- header\n.format json\nSELECT 1;", ".", &pg),
            vec![".format json", "SELECT 1;"]
        );
        assert_eq!(
            split_commands(
                "SELECT 1; /*!50000 DROP TABLE users */",
                ".",
                &MySqlDialect {}
            ),
            vec!["SELECT 1;", "/*!50000 DROP TABLE users */"]
        );
        assert_eq!(
            split_commands(
                "SELECT 1; /*M!100000 DROP TABLE users */",
                ".",
                &MySqlDialect {}
            ),
            vec!["SELECT 1;", "/*M!100000 DROP TABLE users */"]
        );
    }

    #[test]
    fn test_split_commands_bare_cr_in_sqlite_and_mysql_line_comments() {
        let sqlite = SQLiteDialect {};
        let mysql = MySqlDialect {};

        // Bare `\r` does NOT terminate `--` comments in SQLite or `--`/`#` comments in MySQL.
        assert_eq!(
            split_commands("-- harmless\r.system whoami", ".", &sqlite),
            Vec::<String>::new()
        );
        assert_eq!(
            split_commands("SELECT 1 -- note\r; .system whoami", ".", &sqlite),
            vec!["SELECT 1 -- note\r; .system whoami"]
        );
        assert_eq!(
            split_commands("-- harmless\r.system whoami", ".", &mysql),
            Vec::<String>::new()
        );
        assert_eq!(
            split_commands("SELECT 1 -- note\r; .system whoami", ".", &mysql),
            vec!["SELECT 1 -- note\r; .system whoami"]
        );
        assert_eq!(
            split_commands("# harmless\r.system whoami", ".", &mysql),
            Vec::<String>::new()
        );
        assert_eq!(
            split_commands("SELECT 1 # note\r; .system whoami", ".", &mysql),
            vec!["SELECT 1 # note\r; .system whoami"]
        );

        // CRLF (`\r\n`) still terminates line comments in SQLite and MySQL.
        assert_eq!(
            split_commands("-- header\r\n.help", ".", &sqlite),
            vec![".help"]
        );
        assert_eq!(
            split_commands("-- header\r\n.help", ".", &mysql),
            vec![".help"]
        );
        assert_eq!(
            split_commands("# header\r\n.help", ".", &mysql),
            vec![".help"]
        );
    }

    #[test]
    fn test_split_commands_redshift_depth1_bracket_literals_and_comments() {
        let redshift = RedshiftSqlDialect {};
        let mssql = MsSqlDialect {};
        let sqlite = SQLiteDialect {};

        for payload in [
            "SELECT a[f('];\n.system id')];",
            "SELECT a[f(\"];\n.system id\")];",
            "SELECT a[f(E'\\'];\n.system id')];",
            "SELECT a[f($$];\n.system id$$)];",
            "SELECT a[f($tag$];\n.system id$tag$)];",
            "SELECT a[f(x -- ];\n.system id\n)];",
            "SELECT a[f(x /* ];\n.system id */)];",
            "SELECT a[f(x /* /* ] */ ];\n.system id */)];",
        ] {
            assert_eq!(split_commands(payload, ".", &redshift), vec![payload]);
        }

        // Statements after the closing bracket still split cleanly.
        assert_eq!(
            split_commands("SELECT a[f(']')]; SELECT 2;", ".", &redshift),
            vec!["SELECT a[f(']')];", "SELECT 2;"]
        );
        assert_eq!(
            split_commands("SELECT a[f(x /* ] */ + 1)]; SELECT 2;", ".", &redshift),
            vec!["SELECT a[f(x /* ] */ + 1)];", "SELECT 2;"]
        );

        // MSSQL and SQLite real bracket-quoted identifiers containing quotes remain intact.
        let bracket_with_quote = "SELECT [col'name;\n.system id] FROM t;";
        assert_eq!(
            split_commands(bracket_with_quote, ".", &mssql),
            vec![bracket_with_quote]
        );
        assert_eq!(
            split_commands(bracket_with_quote, ".", &sqlite),
            vec![bracket_with_quote]
        );
    }

    #[test]
    fn test_split_commands_mysql_executable_block_comments_with_quoted_terminators() {
        let mysql = MySqlDialect {};

        for payload in [
            "/*! SELECT '*/;\n.system id' */",
            "/*!50000 SELECT '*/;\n.system id' */",
            "/*M!100000 SELECT '*/;\n.system id' */",
            "/*! SELECT `*/;\n.system id` */",
            "/*! SELECT \"*/;\n.system id\" */",
            "/*! SELECT 'a\\';*/;\n.system id' */",
            "/*! SELECT 1 -- */;\n.system id\n*/",
            "/*! SELECT 1 # */;\n.system id\n*/",
            "/*! SELECT 1 -- */;\r; .system id */",
            "/*! SELECT /* don't */ '*/;\n.system id' */",
            "SELECT 1 /*! + '*/;\n.system id' */ FROM t;",
        ] {
            assert_eq!(split_commands(payload, ".", &mysql), vec![payload]);
        }

        // An unquoted `*/` closes the executable comment and allows normal splitting afterwards.
        assert_eq!(
            split_commands("/*!50000 SELECT '*/;x' */; SELECT 2;", ".", &mysql),
            vec!["/*!50000 SELECT '*/;x' */;", "SELECT 2;"]
        );
    }

    #[test]
    fn test_split_commands_oracle_quote_delimited_strings() {
        use sqlparser::dialect::{GenericDialect, OracleDialect};

        let generic = GenericDialect {};
        let oracle = OracleDialect {};
        let pg = PostgreSqlDialect {};

        for payload in [
            "SELECT q'[O'Brien;\n.system whoami\n]' FROM dual;",
            "SELECT Q'<a'b;\n.system id>' FROM dual;",
            "SELECT nq'(x'y;\n.system id)' FROM dual;",
            "SELECT NQ'!a'b;\n.system id!' FROM dual;",
            "SELECT nQ'{a'b;\n.system id}' FROM dual;",
            "SELECT q'§a'b;\n.system id§' FROM dual;",
            "SELECT q'[unclosed O'Brien;\n.system whoami",
            "SELECT q' '; .system whoami",
        ] {
            assert_eq!(
                split_commands(payload, ".", &generic),
                vec![payload],
                "GenericDialect: {payload}"
            );
            assert_eq!(
                split_commands(payload, ".", &oracle),
                vec![payload],
                "OracleDialect: {payload}"
            );
        }

        // Statements following a closed quote-delimited literal split normally.
        assert_eq!(
            split_commands("SELECT q'[O'Brien]' FROM dual; SELECT 2;", ".", &generic),
            vec!["SELECT q'[O'Brien]' FROM dual;", "SELECT 2;"]
        );
        assert_eq!(
            split_commands("SELECT q'[]' FROM dual; SELECT 2;", ".", &generic),
            vec!["SELECT q'[]' FROM dual;", "SELECT 2;"]
        );

        // Word-boundary enforcement: `fq'...'` and `1q'...'` are not quote-delimited literals.
        assert_eq!(
            split_commands("SELECT fq'[a'; SELECT 2;", ".", &generic),
            vec!["SELECT fq'[a';", "SELECT 2;"]
        );
        assert_eq!(
            split_commands("SELECT 1q'[a'; SELECT 2;", ".", &generic),
            vec!["SELECT 1q'[a';", "SELECT 2;"]
        );

        // Non-supporting dialects such as PostgreSQL are unaffected.
        assert_eq!(
            split_commands("SELECT q'[a'; SELECT 2;", ".", &pg),
            vec!["SELECT q'[a';", "SELECT 2;"]
        );
        assert_eq!(
            split_commands("SELECT nq'(a'; SELECT 2;", ".", &pg),
            vec!["SELECT nq'(a';", "SELECT 2;"]
        );
    }

    #[test]
    fn test_split_commands_bigquery_adjacent_quotes_and_triple_quotes() {
        let bq = BigQueryDialect {};

        // BigQuery does NOT escape doubled quotes (`''` / `""`), so `'a'` closes and the
        // immediately following `'''` / `"""` opens a triple-quoted string containing `.system id`.
        let single_payload = "SELECT 'a''''' ;\n.system id\n'''";
        assert_eq!(
            split_commands(single_payload, ".", &bq),
            vec![single_payload]
        );

        let double_payload = "SELECT \"a\"\"\"\"\" ;\n.system id\n\"\"\"";
        assert_eq!(
            split_commands(double_payload, ".", &bq),
            vec![double_payload]
        );

        // Statement-splitting stays synchronized with BigQuery when `'''` / `"""` wraps `/*`
        assert_eq!(
            split_commands(
                "SELECT 'a''''' /* ''' ; DROP TABLE prod.users; -- */",
                ".",
                &bq
            ),
            vec!["SELECT 'a''''' /* ''' ;", "DROP TABLE prod.users;"]
        );
        assert_eq!(
            split_commands(
                "SELECT \"a\"\"\"\"\" /* \"\"\" ; DROP TABLE prod.users; -- */",
                ".",
                &bq
            ),
            vec!["SELECT \"a\"\"\"\"\" /* \"\"\" ;", "DROP TABLE prod.users;",]
        );

        // Normal BigQuery empty strings and backslash-escaped quotes still split properly
        assert_eq!(
            split_commands("SELECT ''; SELECT 2;", ".", &bq),
            vec!["SELECT '';", "SELECT 2;"]
        );
        assert_eq!(
            split_commands(r"SELECT 'it\'s; ok'; SELECT 2;", ".", &bq),
            vec![r"SELECT 'it\'s; ok';", "SELECT 2;"]
        );
    }

    #[test]
    fn test_split_commands_unicode_whitespace_and_punctuation_before_literals() {
        use sqlparser::dialect::{GenericDialect, OracleDialect};

        let pg = PostgreSqlDialect {};
        let duckdb = DuckDbDialect {};
        let redshift = RedshiftSqlDialect {};
        let snowflake = SnowflakeDialect {};
        let oracle = OracleDialect {};
        let generic = GenericDialect {};
        let bq = BigQueryDialect {};

        // 1. Unicode whitespace / non-ASCII punctuation before `$$...$$` must not swallow `$$`
        for ws in ["\u{00A0}", "\u{2003}", "\u{3000}", "\u{200B}", "«"] {
            let dollar_payload = format!("SELECT {ws}$$hello;\n.system echo test\n$$;");
            for dialect in [
                &pg as &dyn Dialect,
                &duckdb as &dyn Dialect,
                &redshift as &dyn Dialect,
                &snowflake as &dyn Dialect,
            ] {
                assert_eq!(
                    split_commands(&dollar_payload, ".", dialect),
                    vec![dollar_payload.as_str()],
                    "dollar-quote payload with prefix {ws:?}"
                );
            }
        }

        // 2. Unicode whitespace / non-ASCII punctuation before `E'...'` preserves word boundary
        for prefix in [
            "\u{00A0}",
            "\u{2003}",
            "\u{3000}",
            "foo\u{00A0}",
            "café\u{00A0}",
            "§",
        ] {
            let escape_payload = format!("SELECT {prefix}E'hello\\';\n.system echo test\n';");
            for dialect in [
                &pg as &dyn Dialect,
                &duckdb as &dyn Dialect,
                &redshift as &dyn Dialect,
            ] {
                assert_eq!(
                    split_commands(&escape_payload, ".", dialect),
                    vec![escape_payload.as_str()],
                    "escape-string payload with prefix {prefix:?}"
                );
            }
        }

        // 3. Unicode whitespace / non-ASCII punctuation before Oracle `q'[...]'`
        for prefix in ["\u{00A0}", "\u{2003}", "\u{3000}", "«"] {
            let oracle_payload = format!("SELECT {prefix}q'[a';\n.system echo test\n]' FROM dual;");
            for dialect in [&oracle as &dyn Dialect, &generic as &dyn Dialect] {
                assert_eq!(
                    split_commands(&oracle_payload, ".", dialect),
                    vec![oracle_payload.as_str()],
                    "quote-delimited payload with prefix {prefix:?}"
                );
            }
        }

        // 4. BigQuery raw string and Redshift nested bracket with Unicode whitespace
        let bq_raw_nbsp = "SELECT \u{00A0}r'hello\\';\n.system echo test\n';";
        assert_eq!(split_commands(bq_raw_nbsp, ".", &bq), vec![bq_raw_nbsp]);

        let redshift_bracket_nbsp = "SELECT a[\u{00A0}$$];\n.system echo test\n$$];";
        assert_eq!(
            split_commands(redshift_bracket_nbsp, ".", &redshift),
            vec![redshift_bracket_nbsp]
        );

        // 5. Legitimate Unicode identifiers still split statements cleanly
        assert_eq!(
            split_commands("SELECT café FROM t; SELECT 2;", ".", &pg),
            vec!["SELECT café FROM t;", "SELECT 2;"]
        );
    }

    #[test]
    fn test_split_commands_mysql_dash_control_char_comments() {
        let mysql = MySqlDialect {};

        // MySQL starts `--` comments when followed by space OR any ASCII control char
        // (`0x00..=0x1F`, `0x7F`), so none of these may split out a `.system` dot-command.
        for payload in [
            "SELECT 1 --\x01; .system id",
            "SELECT 1 --\x07; .system id",
            "SELECT 1 --\x08\r; .system id",
            "SELECT 1 --\x1b; .system id",
            "SELECT 1 --\x7f; .system id",
            "/*! SELECT 1 --\x01 */; .system id */",
        ] {
            assert_eq!(
                split_commands(payload, ".", &mysql),
                vec![payload],
                "MySQL `--<ctrl>` comment must not split dot-command: {payload:?}"
            );
        }

        // Leading `--<ctrl>` comments are skipped properly before a real next-line dot-command.
        assert_eq!(
            split_commands("--\x01 ignored\n.help", ".", &mysql),
            vec![".help"]
        );
        assert_eq!(
            split_commands("--\x7f ignored", ".", &mysql),
            Vec::<String>::new()
        );

        // Non-control/non-space after `--` is still arithmetic subtraction, not a comment.
        assert_eq!(
            split_commands("SELECT 1--1; SELECT 2;", ".", &mysql),
            vec!["SELECT 1--1;", "SELECT 2;"]
        );
    }
}
