use crate::metadata;
use crate::results::PolarsQueryResult;
use polars::frame::DataFrame;
use polars_sql::SQLContext;
use rsql_driver::{
    BoxFuture, BoxQueryResult, Error, Metadata, Result, TypedConnection, ValueRef, redact_url,
    write_date, write_datetime, write_decimal, write_time,
};
use sqlparser::ast::{TableFactor, Visit, Visitor};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::{Parser, ParserOptions};
use std::borrow::Cow;
use std::fmt::{Debug, Formatter, Write};
use std::future::Future;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;

struct DisallowTableFunctions;

impl Visitor for DisallowTableFunctions {
    type Break = String;

    fn pre_visit_table_factor(&mut self, table_factor: &TableFactor) -> ControlFlow<Self::Break> {
        match table_factor {
            TableFactor::Table {
                name,
                args: Some(_),
                ..
            }
            | TableFactor::Function { name, .. } => ControlFlow::Break(name.to_string()),
            TableFactor::TableFunction { expr, .. } => ControlFlow::Break(expr.to_string()),
            _ => ControlFlow::Continue(()),
        }
    }
}

/// Validates SQL before handing it to Polars `SQLContext::execute`, blocking file-reading table
/// functions (`read_csv`, `read_parquet`, `read_ipc`, `read_json`, etc.) that would bypass
/// rsql's path validation, prevalidation, and SSRF controls.
fn validate_polars_sql(sql: &str) -> Result<()> {
    let parser = Parser::new(&GenericDialect).with_options(ParserOptions {
        trailing_commas: true,
        ..ParserOptions::default()
    });
    let statements = parser
        .try_with_sql(sql)
        .and_then(|mut p| p.parse_statements())
        .map_err(|error| Error::query(error.to_string()))?;
    if let ControlFlow::Break(fn_name) = statements.visit(&mut DisallowTableFunctions) {
        return Err(Error::query(format!(
            "Polars SQL table function '{fn_name}' is disabled; connect to external files or URLs via rsql drivers instead"
        )));
    }
    Ok(())
}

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
        validate_polars_sql(sql.as_ref())?;

        #[cfg(not(target_family = "wasm"))]
        {
            let context = Arc::clone(&self.context);
            let sql_owned = sql.into_owned();
            tokio::task::spawn_blocking(move || {
                let lazy_frame = {
                    let mut guard = context.blocking_lock();
                    guard.execute(&sql_owned).map_err(Error::io_from)?
                };
                lazy_frame.collect().map_err(Error::io_from)
            })
            .await
            .map_err(Error::io_from)?
        }

        #[cfg(target_family = "wasm")]
        {
            let lazy_frame = {
                let mut guard = self.context.lock().await;
                guard.execute(sql.as_ref()).map_err(Error::io_from)?
            };
            lazy_frame.collect().map_err(Error::io_from)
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
        .and_then(std::ffi::OsStr::to_str)
        .ok_or_else(|| Error::invalid_url("Invalid file name"))?;
    let trimmed = file_name.trim_start_matches('.');
    let table_name = trimmed.split('.').next().unwrap_or(trimmed);
    if table_name.is_empty() {
        return Err(Error::invalid_url("Invalid file name"));
    }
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
        let sql = substitute_params(sql, params)?;
        let data_frame = self.collect_query(sql).await?;
        let rows = u64::try_from(data_frame.height()).map_err(Error::io_from)?;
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
        let sql = substitute_params(sql, params)?;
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

fn is_ident_start(ch: char) -> bool {
    ch.is_alphabetic() || matches!(ch, '_' | '#' | '@')
}

fn is_ident_part(ch: char) -> bool {
    ch.is_alphabetic() || ch.is_ascii_digit() || matches!(ch, '@' | '$' | '#' | '_')
}

fn skip_quoted(sql: &str, start: usize, quote: char) -> usize {
    let mut i = start + quote.len_utf8();
    while let Some(pos) = sql.get(i..).and_then(|rest| rest.find(quote)) {
        i += pos + quote.len_utf8();
        if sql.get(i..).is_some_and(|after| after.starts_with(quote)) {
            i += quote.len_utf8();
        } else {
            return i;
        }
    }
    sql.len()
}

/// Skip a PostgreSQL / `GenericDialect` escape string literal (`E'...'` / `e'...'`)
/// supporting both `\'` backslash escapes and `''` doubled-quote escapes.
fn skip_escaped_single_quoted(sql: &str, quote_start: usize) -> usize {
    let mut i = quote_start + 1;
    while let Some(rest) = sql.get(i..) {
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if ch == '\\' {
            i += 1;
            if let Some(escaped) = sql.get(i..).and_then(|s| s.chars().next()) {
                i += escaped.len_utf8();
            }
        } else if ch == '\'' {
            i += 1;
            if sql.get(i..).is_some_and(|after| after.starts_with('\'')) {
                i += 1;
            } else {
                return i;
            }
        } else {
            i += ch.len_utf8();
        }
    }
    sql.len()
}

/// Skip an Oracle / `GenericDialect` quote-delimited string literal (`q'[...]'`, `q'(...)'`,
/// `q'{...}'`, `q'<...>'`, `q'|...|'`). `quote_start` points to the opening `'`.
fn skip_q_quoted(sql: &str, quote_start: usize) -> Option<usize> {
    let delim_start = quote_start + 1;
    let delim = sql.get(delim_start..)?.chars().next()?;
    if delim.is_whitespace() {
        return None;
    }
    let closing = match delim {
        '[' => ']',
        '(' => ')',
        '{' => '}',
        '<' => '>',
        other => other,
    };
    let mut i = delim_start + delim.len_utf8();
    while let Some(rest) = sql.get(i..) {
        let Some(ch) = rest.chars().next() else {
            break;
        };
        i += ch.len_utf8();
        if ch == closing && sql.get(i..).is_some_and(|after| after.starts_with('\'')) {
            return Some(i + 1);
        }
    }
    Some(sql.len())
}

fn skip_block_comment(sql: &str, start: usize) -> usize {
    let mut i = start + 2;
    let mut depth = 1usize;
    while depth > 0
        && let Some(rest) = sql.get(i..)
        && let Some(ch) = rest.chars().next()
    {
        if ch == '/' && rest.starts_with("/*") {
            depth += 1;
            i += 2;
        } else if ch == '*' && rest.starts_with("*/") {
            depth -= 1;
            i += 2;
        } else {
            i += ch.len_utf8();
        }
    }
    i
}

/// Parse a `GenericDialect` / PostgreSQL dollar-quote opening delimiter (`$$` or `$tag$`).
/// Caller guarantees `sql` starts with `'$'` at `start`.
fn parse_dollar_tag(sql: &str, start: usize) -> Option<&str> {
    let rest = sql.get(start..)?;
    let mut chars = rest.char_indices();
    let _ = chars.next()?;
    for (offset, ch) in chars {
        if ch == '$' {
            return rest.get(..offset + 1);
        }
        if !(ch.is_alphanumeric() || ch == '_') {
            return None;
        }
    }
    None
}

/// Substitute `?` placeholders with inline values for engines without native bind support.
fn substitute_params<'a>(sql: &'a str, params: &[ValueRef<'_>]) -> Result<Cow<'a, str>> {
    if params.is_empty() || !sql.contains('?') {
        return Ok(Cow::Borrowed(sql));
    }

    let mut result: Option<String> = None;
    let mut copy_from = 0usize;
    let mut param_index = 0usize;
    let mut i = 0usize;

    while let Some(rest) = sql.get(i..) {
        let Some(ch) = rest.chars().next() else {
            break;
        };
        match ch {
            '\'' | '"' | '`' => {
                i = skip_quoted(sql, i, ch);
            }
            '-' if rest.starts_with("--") => {
                i += rest.find('\n').map_or(rest.len(), |offset| offset + 1);
            }
            '/' if rest.starts_with("/*") => {
                i = skip_block_comment(sql, i);
            }
            '$' => {
                if let Some(tag) = parse_dollar_tag(sql, i) {
                    let body_start = i + tag.len();
                    if let Some(rel_end) = sql.get(body_start..).and_then(|s| s.find(tag)) {
                        i = body_start + rel_end + tag.len();
                    } else {
                        i = sql.len();
                    }
                } else {
                    i += 1;
                }
            }
            '?' => {
                if let Some(value) = params.get(param_index) {
                    let out = result
                        .get_or_insert_with(|| String::with_capacity(sql.len() + params.len() * 8));
                    out.push_str(sql.get(copy_from..i).unwrap_or_default());
                    let preceded_by_minus = out.ends_with('-');
                    let value_start = out.len();
                    write_value_inline(value, out)?;
                    if preceded_by_minus
                        && out
                            .get(value_start..)
                            .is_some_and(|text| text.starts_with('-'))
                    {
                        out.insert(value_start, ' ');
                    }
                    param_index += 1;
                    i += 1;
                    copy_from = i;
                } else {
                    i += 1;
                }
            }
            c if is_ident_start(c) => {
                if matches!(c, 'e' | 'E')
                    && sql
                        .get(i + 1..)
                        .is_some_and(|after| after.starts_with('\''))
                {
                    i = skip_escaped_single_quoted(sql, i + 1);
                } else if matches!(c, 'q' | 'Q')
                    && sql
                        .get(i + 1..)
                        .is_some_and(|after| after.starts_with('\''))
                    && let Some(end) = skip_q_quoted(sql, i + 1)
                {
                    i = end;
                } else {
                    i += c.len_utf8();
                    for next in rest.chars().skip(1).take_while(|&next| is_ident_part(next)) {
                        i += next.len_utf8();
                    }
                }
            }
            c => {
                i += c.len_utf8();
            }
        }
    }

    match result {
        Some(mut out) => {
            out.push_str(sql.get(copy_from..).unwrap_or_default());
            Ok(Cow::Owned(out))
        }
        None => Ok(Cow::Borrowed(sql)),
    }
}

fn write_quoted_str(value: &str, out: &mut String) {
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push('\'');
        }
        out.push(ch);
    }
    out.push('\'');
}

fn write_finite_float<T: std::fmt::Display>(value: T, out: &mut String) -> Result<()> {
    let start = out.len();
    write!(out, "{value}").map_err(Error::io_from)?;
    if !out.get(start..).is_some_and(|slice| slice.contains('.')) {
        out.push_str(".0");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NumericCastType {
    Float4,
    Double,
    BigInt,
    UInt64,
    Int128,
}

impl NumericCastType {
    const fn as_sql(self) -> &'static str {
        match self {
            Self::Float4 => "FLOAT4",
            Self::Double => "DOUBLE",
            Self::BigInt => "BIGINT",
            Self::UInt64 => "UINT64",
            Self::Int128 => "INT128",
        }
    }
}

#[derive(Clone, Copy)]
enum NumericKind {
    F32,
    F64,
    Int {
        negative: bool,
        gt_i64_max: bool,
        needs_i128: bool,
    },
}

impl NumericKind {
    fn from_i128(v: i128) -> Self {
        Self::Int {
            negative: v < 0,
            gt_i64_max: false,
            needs_i128: i64::try_from(v).is_err(),
        }
    }

    fn from_u128(v: u128) -> Self {
        Self::Int {
            negative: false,
            gt_i64_max: i64::try_from(v).is_err(),
            needs_i128: u64::try_from(v).is_err(),
        }
    }
}

fn classify_numeric(value: &ValueRef<'_>) -> Option<NumericKind> {
    match value {
        ValueRef::F32(_) => Some(NumericKind::F32),
        ValueRef::F64(_) => Some(NumericKind::F64),
        ValueRef::Decimal(v) if v.scale() > 0 => Some(NumericKind::F64),
        ValueRef::I8(v) => Some(NumericKind::from_i128(i128::from(*v))),
        ValueRef::I16(v) => Some(NumericKind::from_i128(i128::from(*v))),
        ValueRef::I32(v) => Some(NumericKind::from_i128(i128::from(*v))),
        ValueRef::I64(v) => Some(NumericKind::from_i128(i128::from(*v))),
        ValueRef::I128(v) => Some(NumericKind::from_i128(*v)),
        ValueRef::Decimal(v) => Some(NumericKind::from_i128(v.mantissa())),
        ValueRef::U8(v) => Some(NumericKind::from_u128(u128::from(*v))),
        ValueRef::U16(v) => Some(NumericKind::from_u128(u128::from(*v))),
        ValueRef::U32(v) => Some(NumericKind::from_u128(u128::from(*v))),
        ValueRef::U64(v) => Some(NumericKind::from_u128(u128::from(*v))),
        ValueRef::U128(v) => Some(NumericKind::from_u128(*v)),
        _ => None,
    }
}

fn required_cast_type(value: &ValueRef<'_>) -> Result<Option<NumericCastType>> {
    match value {
        ValueRef::F32(v) if !v.is_finite() => Ok(Some(NumericCastType::Float4)),
        ValueRef::F64(v) if !v.is_finite() => Ok(Some(NumericCastType::Double)),
        ValueRef::I64(v) if *v == i64::MIN => Ok(Some(NumericCastType::BigInt)),
        ValueRef::U64(v) if i64::try_from(*v).is_err() => Ok(Some(NumericCastType::UInt64)),
        ValueRef::I128(v) => {
            if *v == i128::from(i64::MIN) {
                Ok(Some(NumericCastType::BigInt))
            } else if i64::try_from(*v).is_err() {
                Ok(Some(NumericCastType::Int128))
            } else {
                Ok(None)
            }
        }
        ValueRef::U128(v) => {
            if i64::try_from(*v).is_ok() {
                Ok(None)
            } else if u64::try_from(*v).is_ok() {
                Ok(Some(NumericCastType::UInt64))
            } else if i128::try_from(*v).is_ok() {
                Ok(Some(NumericCastType::Int128))
            } else {
                Err(Error::conversion(format!(
                    "Polars SQL does not support u128 parameter value {v} exceeding i128::MAX"
                )))
            }
        }
        ValueRef::Decimal(v) if v.scale() == 0 => {
            let mantissa = v.mantissa();
            if mantissa == i128::from(i64::MIN) {
                Ok(Some(NumericCastType::BigInt))
            } else if i64::try_from(mantissa).is_err() {
                Ok(Some(NumericCastType::Int128))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

fn array_cast_type(items: &[rsql_driver::Value]) -> Result<Option<NumericCastType>> {
    let mut needs_cast = false;
    let mut has_f32 = false;
    let mut has_f64 = false;
    let mut has_int = false;
    let mut has_negative_int = false;
    let mut has_gt_i64_max = false;
    let mut has_int128 = false;

    for item in items {
        let value = item.as_ref();
        if matches!(value, ValueRef::Null) {
            continue;
        }
        if required_cast_type(&value)?.is_some() {
            needs_cast = true;
        }
        match classify_numeric(&value) {
            Some(NumericKind::F32) => has_f32 = true,
            Some(NumericKind::F64) => has_f64 = true,
            Some(NumericKind::Int {
                negative,
                gt_i64_max,
                needs_i128,
            }) => {
                has_int = true;
                has_negative_int |= negative;
                has_gt_i64_max |= gt_i64_max;
                has_int128 |= needs_i128;
            }
            None => return Ok(None),
        }
    }

    let mixed_float_and_int = (has_f32 || has_f64) && has_int;
    if !needs_cast && !mixed_float_and_int {
        return Ok(None);
    }

    let cast_type = if has_f64 || mixed_float_and_int {
        NumericCastType::Double
    } else if has_f32 {
        NumericCastType::Float4
    } else if has_int128 || (has_gt_i64_max && has_negative_int) {
        NumericCastType::Int128
    } else if has_gt_i64_max {
        NumericCastType::UInt64
    } else {
        NumericCastType::BigInt
    };
    Ok(Some(cast_type))
}

fn write_float_text<T: std::fmt::Display>(
    as_f64: f64,
    display_val: T,
    out: &mut String,
) -> Result<()> {
    if as_f64.is_nan() {
        out.push_str("NaN");
    } else if as_f64.is_infinite() {
        out.push_str(if as_f64.is_sign_negative() {
            "-inf"
        } else {
            "inf"
        });
    } else {
        write_finite_float(display_val, out)?;
    }
    Ok(())
}

fn write_numeric_text(value: &ValueRef<'_>, out: &mut String) -> Result<()> {
    match value {
        ValueRef::I8(v) => write!(out, "{v}").map_err(Error::io_from)?,
        ValueRef::I16(v) => write!(out, "{v}").map_err(Error::io_from)?,
        ValueRef::I32(v) => write!(out, "{v}").map_err(Error::io_from)?,
        ValueRef::I64(v) => write!(out, "{v}").map_err(Error::io_from)?,
        ValueRef::I128(v) => write!(out, "{v}").map_err(Error::io_from)?,
        ValueRef::U8(v) => write!(out, "{v}").map_err(Error::io_from)?,
        ValueRef::U16(v) => write!(out, "{v}").map_err(Error::io_from)?,
        ValueRef::U32(v) => write!(out, "{v}").map_err(Error::io_from)?,
        ValueRef::U64(v) => write!(out, "{v}").map_err(Error::io_from)?,
        ValueRef::U128(v) => write!(out, "{v}").map_err(Error::io_from)?,
        ValueRef::F32(v) => write_float_text(f64::from(*v), *v, out)?,
        ValueRef::F64(v) => write_float_text(*v, *v, out)?,
        ValueRef::Decimal(v) => write_decimal(*v, out).map_err(Error::io_from)?,
        _ => return Err(Error::conversion("Polars numeric cast requires a number")),
    }
    Ok(())
}

fn write_cast_numeric(
    value: &ValueRef<'_>,
    cast_type: NumericCastType,
    out: &mut String,
) -> Result<()> {
    out.push_str("CAST('");
    write_numeric_text(value, out)?;
    out.push_str("' AS ");
    out.push_str(cast_type.as_sql());
    out.push(')');
    Ok(())
}

fn write_value_inline(value: &ValueRef<'_>, out: &mut String) -> Result<()> {
    if let Some(cast_type) = required_cast_type(value)? {
        return write_cast_numeric(value, cast_type, out);
    }
    match value {
        ValueRef::Null => out.push_str("NULL"),
        ValueRef::Bool(v) => out.push_str(if *v { "TRUE" } else { "FALSE" }),
        ValueRef::Str(v) | ValueRef::Json(v) => write_quoted_str(v, out),
        ValueRef::Bytes(v) => {
            out.push_str("X'");
            for byte in *v {
                write!(out, "{byte:02x}").map_err(Error::io_from)?;
            }
            out.push('\'');
        }
        ValueRef::Date(v) => {
            out.push_str("DATE '");
            write_date(*v, out).map_err(Error::io_from)?;
            out.push('\'');
        }
        ValueRef::Time(v) => {
            out.push_str("TIME '");
            write_time(*v, out).map_err(Error::io_from)?;
            out.push('\'');
        }
        ValueRef::DateTime(v) => {
            out.push_str("TIMESTAMP '");
            write_datetime(*v, out).map_err(Error::io_from)?;
            out.push('\'');
        }
        ValueRef::Timestamp(v) => {
            let utc = jiff::tz::Offset::UTC.to_datetime(*v);
            out.push_str("TIMESTAMP '");
            write_datetime(utc, out).map_err(Error::io_from)?;
            out.push('\'');
        }
        ValueRef::Uuid(v) => {
            out.push('\'');
            let mut buf = [0u8; 36];
            out.push_str(v.hyphenated().encode_lower(&mut buf));
            out.push('\'');
        }
        ValueRef::Array(items) => {
            let uniform_cast = array_cast_type(items)?;
            out.push_str("ARRAY[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                let elem = item.as_ref();
                if let Some(cast_type) = uniform_cast {
                    if matches!(elem, ValueRef::Null) {
                        out.push_str("NULL");
                    } else {
                        write_cast_numeric(&elem, cast_type, out)?;
                    }
                } else {
                    write_value_inline(&elem, out)?;
                }
            }
            out.push(']');
        }
        ValueRef::Map(_) => {
            return Err(Error::conversion(
                "Polars SQL does not support Map parameter values",
            ));
        }
        numeric => write_numeric_text(numeric, out)?,
    }
    Ok(())
}

#[expect(
    clippy::missing_fields_in_debug,
    reason = "SQLContext does not implement Debug"
)]
impl Debug for Connection {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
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
            .to_owned_values()
            .expect("read user values");
        assert_eq!(
            row1,
            vec![Value::I64(1), Value::String("John Doe".to_string())]
        );

        let row2 = query_result
            .next()
            .await?
            .expect("second row")
            .to_owned_values()
            .expect("read user values");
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
    fn test_substitute_params_empty() -> Result<()> {
        let sql = "SELECT * FROM users";
        let result = substitute_params(sql, &[])?;
        assert!(matches!(result, Cow::Borrowed(_)));
        assert_eq!(result, "SELECT * FROM users");
        Ok(())
    }

    #[test]
    fn test_substitute_params_with_values() -> Result<()> {
        let id: i32 = 42;
        let name = "Alice";
        let raw: [&dyn rsql_driver::ToSql; 2] = [&id, &name];
        let params = collect_params(&raw);
        let result = substitute_params("SELECT * FROM users WHERE id = ? AND name = ?", &params)?;
        assert_eq!(
            result,
            "SELECT * FROM users WHERE id = 42 AND name = 'Alice'"
        );
        Ok(())
    }

    #[test]
    fn test_substitute_params_preserves_string_literal() -> Result<()> {
        let id: i32 = 1;
        let raw: [&dyn rsql_driver::ToSql; 1] = [&id];
        let params = collect_params(&raw);
        let result = substitute_params("SELECT * FROM t WHERE x = '?' AND id = ?", &params)?;
        assert_eq!(result, "SELECT * FROM t WHERE x = '?' AND id = 1");
        Ok(())
    }

    #[test]
    fn test_substitute_params_null() -> Result<()> {
        let val: Option<String> = None;
        let raw: [&dyn rsql_driver::ToSql; 1] = [&val];
        let params = collect_params(&raw);
        let result = substitute_params("SELECT * FROM t WHERE x = ?", &params)?;
        assert_eq!(result, "SELECT * FROM t WHERE x = NULL");
        Ok(())
    }

    #[test]
    fn test_substitute_params_bytes() -> Result<()> {
        let bytes = vec![0x00u8, 0xab, 0xff];
        let raw: [&dyn rsql_driver::ToSql; 1] = [&bytes];
        let params = collect_params(&raw);
        let result = substitute_params("SELECT ?", &params)?;
        assert_eq!(result, "SELECT X'00abff'");
        Ok(())
    }

    #[test]
    fn test_substitute_params_edge_cases_and_get_table_name() -> Result<()> {
        // Double-quoted identifier containing '?', bools, escaped single quote in str, extra '?'
        let b_true = true;
        let b_false = false;
        let quoted = "O'Brien";
        let raw: [&dyn rsql_driver::ToSql; 3] = [&b_true, &b_false, &quoted];
        let params = collect_params(&raw);
        let result = substitute_params(
            r#"SELECT "col?" FROM t WHERE a = ? AND b = ? AND name = ? AND extra = ?"#,
            &params,
        )?;
        assert_eq!(
            result,
            r#"SELECT "col?" FROM t WHERE a = TRUE AND b = FALSE AND name = 'O''Brien' AND extra = ?"#
        );

        // Placeholder only inside quotes with params supplied -> Cow::Borrowed
        let one: i32 = 1;
        let raw_one: [&dyn rsql_driver::ToSql; 1] = [&one];
        let params_one = collect_params(&raw_one);
        let borrowed = substitute_params("SELECT '?' FROM t", &params_one)?;
        assert!(matches!(borrowed, Cow::Borrowed(_)));

        // ValueRef::Json must be properly SQL-quoted and single-quote escaped
        let json_sub = substitute_params(
            "SELECT * FROM t WHERE payload = ?",
            &[ValueRef::Json(r#"{"name":"O'Brien"}"#)],
        )?;
        assert_eq!(
            json_sub,
            r#"SELECT * FROM t WHERE payload = '{"name":"O''Brien"}'"#
        );

        // get_table_name
        assert_eq!(get_table_name("/tmp/data/users.csv")?, "users");
        assert_eq!(get_table_name("archive.tar.gz")?, "archive");
        assert!(get_table_name("").is_err());
        assert!(get_table_name("/").is_err());
        Ok(())
    }

    #[test]
    fn test_substitute_params_temporal_uuid_floats_comments_and_composites() -> Result<()> {
        use indexmap::IndexMap;
        use jiff::Timestamp;
        use jiff::civil::{Date, DateTime, Time};
        use rust_decimal::Decimal;
        use uuid::Uuid;

        let date = Date::constant(2025, 1, 15);
        let time = Time::constant(12, 34, 56, 789_000_000);
        let dt = DateTime::constant(2025, 1, 15, 12, 34, 56, 0);
        let ts: Timestamp = "2025-01-15T12:34:56Z".parse()?;
        let uuid = Uuid::nil();
        let dec = Decimal::new(12345, 2);

        let temporal = substitute_params(
            "SELECT ?, ?, ?, ?, ?, ?",
            &[
                ValueRef::Date(date),
                ValueRef::Time(time),
                ValueRef::DateTime(dt),
                ValueRef::Timestamp(ts),
                ValueRef::Uuid(uuid),
                ValueRef::Decimal(dec),
            ],
        )?;
        assert_eq!(
            temporal,
            "SELECT DATE '2025-01-15', TIME '12:34:56.789', TIMESTAMP '2025-01-15T12:34:56', TIMESTAMP '2025-01-15T12:34:56', '00000000-0000-0000-0000-000000000000', 123.45"
        );

        // Finite and non-finite floats
        let floats = substitute_params(
            "SELECT ?, ?, ?, ?, ?, ?, ?, ?",
            &[
                ValueRef::F32(1.0),
                ValueRef::F32(f32::NAN),
                ValueRef::F32(f32::INFINITY),
                ValueRef::F32(f32::NEG_INFINITY),
                ValueRef::F64(2.5),
                ValueRef::F64(f64::NAN),
                ValueRef::F64(f64::INFINITY),
                ValueRef::F64(f64::NEG_INFINITY),
            ],
        )?;
        assert_eq!(
            floats,
            "SELECT 1.0, CAST('NaN' AS FLOAT4), CAST('inf' AS FLOAT4), CAST('-inf' AS FLOAT4), 2.5, CAST('NaN' AS DOUBLE), CAST('inf' AS DOUBLE), CAST('-inf' AS DOUBLE)"
        );

        // Comments (`--` and nested `/* ... */`) must not consume `?` placeholders
        let with_comments = substitute_params(
            "SELECT /* ? /* nested ? */ */ ? -- trailing ?\n, ? FROM t",
            &[ValueRef::I64(7), ValueRef::Str("ok")],
        )?;
        assert_eq!(
            with_comments,
            "SELECT /* ? /* nested ? */ */ 7 -- trailing ?\n, 'ok' FROM t"
        );

        // Doubled quotes inside string literals must not end the literal prematurely
        let escaped_quote_q = substitute_params("SELECT 'a''?b', ? FROM t", &[ValueRef::I64(9)])?;
        assert_eq!(escaped_quote_q, "SELECT 'a''?b', 9 FROM t");

        // All integer/bool/null/json scalar variants, extra placeholders, and unterminated comment
        let scalars = substitute_params(
            "SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?",
            &[
                ValueRef::Null,
                ValueRef::Bool(true),
                ValueRef::Bool(false),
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
                ValueRef::Json(r#"{"k":"v"}"#),
            ],
        )?;
        assert_eq!(
            scalars,
            "SELECT NULL, TRUE, FALSE, -1, -2, -3, -4, -5, 1, 2, 3, 4, 5, '{\"k\":\"v\"}'"
        );

        let extra_placeholder = substitute_params("SELECT ?, ?", &[ValueRef::I64(1)])?;
        assert_eq!(extra_placeholder, "SELECT 1, ?");
        let no_replace = substitute_params("SELECT '?', /* unterminated ?", &[ValueRef::I64(1)])?;
        assert_eq!(no_replace, "SELECT '?', /* unterminated ?");

        // Adversarial Array payload must be quoted and escaped, never injected raw
        let adversarial_arr = vec![
            Value::String("a'], (SELECT 1) --".to_string()),
            Value::String("O'Brien".to_string()),
            Value::I64(42),
        ];
        let arr_sql = substitute_params("SELECT ?", &[ValueRef::Array(&adversarial_arr)])?;
        assert_eq!(
            arr_sql,
            "SELECT ARRAY['a''], (SELECT 1) --', 'O''Brien', 42]"
        );

        // Map parameter (and Array containing Map) must be rejected cleanly
        let mut map = IndexMap::new();
        map.insert(
            Value::String("k".to_string()),
            Value::String("'; DROP TABLE users; --".to_string()),
        );
        assert!(substitute_params("SELECT ?", &[ValueRef::Map(&map)]).is_err());
        let nested_map_arr = vec![Value::Map(Box::new(map))];
        assert!(substitute_params("SELECT ?", &[ValueRef::Array(&nested_map_arr)]).is_err());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_polars_executes_typed_and_special_params() -> Result<()> {
        use jiff::Timestamp;
        use jiff::civil::{Date, DateTime, Time};
        use uuid::Uuid;

        let ids = Series::new("id".into(), &[1i64]);
        let df = DataFrame::new_infer_height(vec![Column::from(ids)]).map_err(Error::io_from)?;
        let context = SQLContext::new();
        context.register("t", df.lazy());
        let mut connection = Connection::new("polars://params", context).await?;

        let date = Date::constant(2025, 1, 15);
        let time = Time::constant(12, 34, 56, 0);
        let dt = DateTime::constant(2025, 1, 15, 12, 34, 56, 0);
        let ts: Timestamp = "2025-01-15T12:34:56Z".parse()?;
        let uuid = Uuid::nil();
        let arr = vec![
            Value::String("O'Brien".to_string()),
            Value::String("safe".to_string()),
        ];

        let mut res = TypedConnection::query_refs(
            &mut connection,
            "SELECT ? AS d, ? AS tm, ? AS dt, ? AS ts, ? AS u, ? AS nan_v, ? AS inf_v, ? AS ninf_v, ? AS arr_v FROM t",
            &[
                ValueRef::Date(date),
                ValueRef::Time(time),
                ValueRef::DateTime(dt),
                ValueRef::Timestamp(ts),
                ValueRef::Uuid(uuid),
                ValueRef::F64(f64::NAN),
                ValueRef::F64(f64::INFINITY),
                ValueRef::F64(f64::NEG_INFINITY),
                ValueRef::Array(&arr),
            ],
        )
        .await?;
        let row = res.next().await?.expect("row");
        assert_eq!(row.get_ref(0)?, ValueRef::Date(date));
        assert_eq!(row.get_ref(1)?, ValueRef::Time(time));
        assert_eq!(row.get_ref(2)?, ValueRef::DateTime(dt));
        assert_eq!(row.get_ref(3)?, ValueRef::DateTime(dt));
        assert_eq!(row.get::<&str>(4)?, "00000000-0000-0000-0000-000000000000");
        assert!(row.get::<f64>(5)?.is_nan());
        assert!(row.get::<f64>(6)?.is_infinite() && row.get::<f64>(6)?.is_sign_positive());
        assert!(row.get::<f64>(7)?.is_infinite() && row.get::<f64>(7)?.is_sign_negative());
        assert_eq!(row.get_ref(8)?, ValueRef::Array(&arr));
        drop(res);

        // Map parameter returns error instead of executing unescaped SQL
        let mut map = indexmap::IndexMap::new();
        map.insert(Value::String("a".to_string()), Value::I64(1));
        assert!(
            TypedConnection::query_refs(&mut connection, "SELECT ? FROM t", &[ValueRef::Map(&map)])
                .await
                .is_err()
        );

        TypedConnection::close(&mut connection).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_polars_executes_bytes_params() -> Result<()> {
        let ids = Series::new("id".into(), &[1i64, 2i64]);
        let payloads = Series::new(
            "payload".into(),
            &[[0x00u8, 0xab, 0xff].as_slice(), [].as_slice()],
        );
        let df = DataFrame::new_infer_height(vec![Column::from(ids), Column::from(payloads)])
            .map_err(Error::io_from)?;
        let context = SQLContext::new();
        context.register("blobs", df.lazy());
        let mut connection = Connection::new("polars://bytes", context).await?;

        let non_empty: &[u8] = &[0x00, 0xab, 0xff];
        let empty: &[u8] = &[];

        let mut res = TypedConnection::query_refs(
            &mut connection,
            "SELECT ? AS non_empty, ? AS empty FROM blobs LIMIT 1",
            &[ValueRef::Bytes(non_empty), ValueRef::Bytes(empty)],
        )
        .await?;
        let row = res.next().await?.expect("row");
        assert_eq!(row.get_ref(0)?, ValueRef::Bytes(non_empty));
        assert_eq!(row.get_ref(1)?, ValueRef::Bytes(empty));
        assert_eq!(row.get::<&[u8]>(0)?, non_empty);
        assert_eq!(row.get::<&[u8]>(1)?, empty);
        assert!(res.next().await?.is_none());
        drop(res);

        // Filter binary column with non-empty Vec<u8> parameter
        let non_empty_vec = vec![0x00u8, 0xab, 0xff];
        let mut filtered = connection
            .query("SELECT id FROM blobs WHERE payload = ?", (non_empty_vec,))
            .await?;
        let row = filtered.next().await?.expect("matching non-empty row");
        assert_eq!(row.get::<i64>(0)?, 1);
        assert!(filtered.next().await?.is_none());
        drop(filtered);

        // Filter binary column with empty &[u8] parameter
        let mut filtered_empty = connection
            .query("SELECT id FROM blobs WHERE payload = ?", (empty,))
            .await?;
        let row = filtered_empty.next().await?.expect("matching empty row");
        assert_eq!(row.get::<i64>(0)?, 2);
        assert!(filtered_empty.next().await?.is_none());
        drop(filtered_empty);

        TypedConnection::close(&mut connection).await?;
        Ok(())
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

    #[test]
    fn test_substitute_params_boundary_numerics_and_quotes() -> Result<()> {
        use rust_decimal::Decimal;

        // Boundary integers & decimals
        let sql = substitute_params(
            "SELECT ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?",
            &[
                ValueRef::I64(i64::MIN),
                ValueRef::I64(i64::MIN + 1),
                ValueRef::I64(i64::MAX),
                ValueRef::U64(i64::MAX.cast_unsigned()),
                ValueRef::U64(i64::MAX.cast_unsigned() + 1),
                ValueRef::U64(u64::MAX),
                ValueRef::I128(i128::from(i64::MIN)),
                ValueRef::I128(i128::MAX),
                ValueRef::I128(i128::MIN),
                ValueRef::U128(u128::from(u64::MAX)),
                ValueRef::U128(u128::from(u64::MAX) + 1),
                ValueRef::Decimal(Decimal::from(42)),
                ValueRef::Decimal(Decimal::from(i64::MIN)),
                ValueRef::Decimal(Decimal::MAX),
            ],
        )?;
        assert_eq!(
            sql,
            "SELECT CAST('-9223372036854775808' AS BIGINT), -9223372036854775807, 9223372036854775807, 9223372036854775807, CAST('9223372036854775808' AS UINT64), CAST('18446744073709551615' AS UINT64), CAST('-9223372036854775808' AS BIGINT), CAST('170141183460469231731687303715884105727' AS INT128), CAST('-170141183460469231731687303715884105728' AS INT128), CAST('18446744073709551615' AS UINT64), CAST('18446744073709551616' AS INT128), 42, CAST('-9223372036854775808' AS BIGINT), CAST('79228162514264337593543950335' AS INT128)"
        );

        // u128 > i128::MAX is rejected cleanly
        let err = substitute_params("SELECT ?", &[ValueRef::U128(u128::MAX)]).unwrap_err();
        assert!(matches!(
            err.kind(),
            rsql_driver::ErrorKind::ConversionError(_)
        ));

        // Backtick-quoted identifiers with '?', doubled backticks, and embedded apostrophes
        let bt = substitute_params(
            "SELECT `col?`, `a'b`, `x``?y` FROM t WHERE id = ?",
            &[ValueRef::I64(7)],
        )?;
        assert_eq!(bt, "SELECT `col?`, `a'b`, `x``?y` FROM t WHERE id = 7");

        // Dollar-quoted strings (untagged, tagged, unicode tag, empty, embedded quotes/'?')
        let dq = substitute_params(
            "SELECT $$?$$, $$O'Brien$$, $tag$?'keep'$tag$, $é$?$é$, $$$$, 'keep?', $1, col$a$b, ? FROM t",
            &[ValueRef::I64(42)],
        )?;
        assert_eq!(
            dq,
            "SELECT $$?$$, $$O'Brien$$, $tag$?'keep'$tag$, $é$?$é$, $$$$, 'keep?', $1, col$a$b, 42 FROM t"
        );

        // Unterminated backtick / dollar-quoted / line comment without newline
        assert_eq!(
            substitute_params("SELECT `unterminated ?", &[ValueRef::I64(1)])?,
            "SELECT `unterminated ?"
        );
        assert_eq!(
            substitute_params("SELECT $tag$unterminated ?", &[ValueRef::I64(1)])?,
            "SELECT $tag$unterminated ?"
        );
        assert_eq!(
            substitute_params("SELECT 1 -- trailing ?", &[ValueRef::I64(1)])?,
            "SELECT 1 -- trailing ?"
        );
        assert_eq!(
            substitute_params("SELECT ?, $eof", &[ValueRef::I64(1)])?,
            "SELECT 1, $eof"
        );

        Ok(())
    }

    #[test]
    fn test_substitute_params_uniform_array_casts() -> Result<()> {
        use rust_decimal::Decimal;

        // Pure numeric array needing no cast emits bare literals
        let plain_ints = vec![Value::I64(1), Value::I64(2)];
        assert_eq!(
            substitute_params("SELECT ?", &[ValueRef::Array(&plain_ints)])?,
            "SELECT ARRAY[1, 2]"
        );

        // i128 boundary array widens uniformly to INT128
        let i128_arr = vec![Value::I128(1), Value::I128(i128::MAX)];
        assert_eq!(
            substitute_params("SELECT ?", &[ValueRef::Array(&i128_arr)])?,
            "SELECT ARRAY[CAST('1' AS INT128), CAST('170141183460469231731687303715884105727' AS INT128)]"
        );

        // Uniform numeric casts inside arrays
        let f64_mix = vec![
            Value::F64(1.0),
            Value::F64(f64::NAN),
            Value::F64(f64::INFINITY),
            Value::F64(f64::NEG_INFINITY),
            Value::Null,
        ];
        assert_eq!(
            substitute_params("SELECT ?", &[ValueRef::Array(&f64_mix)])?,
            "SELECT ARRAY[CAST('1.0' AS DOUBLE), CAST('NaN' AS DOUBLE), CAST('inf' AS DOUBLE), CAST('-inf' AS DOUBLE), NULL]"
        );

        let f32_mix = vec![Value::F32(1.0), Value::F32(f32::NAN), Value::Null];
        assert_eq!(
            substitute_params("SELECT ?", &[ValueRef::Array(&f32_mix)])?,
            "SELECT ARRAY[CAST('1.0' AS FLOAT4), CAST('NaN' AS FLOAT4), NULL]"
        );

        let i64_mix = vec![
            Value::I64(i64::MIN),
            Value::I8(-1),
            Value::I16(-2),
            Value::I32(-3),
            Value::U8(1),
            Value::U16(2),
            Value::U32(3),
            Value::I64(i64::MAX),
            Value::Null,
        ];
        assert_eq!(
            substitute_params("SELECT ?", &[ValueRef::Array(&i64_mix)])?,
            "SELECT ARRAY[CAST('-9223372036854775808' AS BIGINT), CAST('-1' AS BIGINT), CAST('-2' AS BIGINT), CAST('-3' AS BIGINT), CAST('1' AS BIGINT), CAST('2' AS BIGINT), CAST('3' AS BIGINT), CAST('9223372036854775807' AS BIGINT), NULL]"
        );

        let u64_mix = vec![
            Value::U64(0),
            Value::U64(1),
            Value::U64(u64::MAX),
            Value::Null,
        ];
        assert_eq!(
            substitute_params("SELECT ?", &[ValueRef::Array(&u64_mix)])?,
            "SELECT ARRAY[CAST('0' AS UINT64), CAST('1' AS UINT64), CAST('18446744073709551615' AS UINT64), NULL]"
        );

        let neg_and_u64_max = vec![Value::I64(-1), Value::U64(u64::MAX)];
        assert_eq!(
            substitute_params("SELECT ?", &[ValueRef::Array(&neg_and_u64_max)])?,
            "SELECT ARRAY[CAST('-1' AS INT128), CAST('18446744073709551615' AS INT128)]"
        );

        let dec_mix = vec![
            Value::Decimal(Decimal::new(12345, 2)),
            Value::Decimal(Decimal::MAX),
        ];
        assert_eq!(
            substitute_params("SELECT ?", &[ValueRef::Array(&dec_mix)])?,
            "SELECT ARRAY[CAST('123.45' AS DOUBLE), CAST('79228162514264337593543950335' AS DOUBLE)]"
        );

        let u128_overflow_arr = vec![Value::U128(1), Value::U128(u128::MAX)];
        assert!(substitute_params("SELECT ?", &[ValueRef::Array(&u128_overflow_arr)]).is_err());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_polars_executes_boundary_numerics_and_quoted_sql() -> Result<()> {
        use rust_decimal::Decimal;

        let id_col = Series::new("id".into(), &[1i64, 2i64]);
        let q_col = Series::new("col?".into(), &["q1", "q2"]);
        let apos_col = Series::new("a'b".into(), &["ap1", "ap2"]);
        let bt_col = Series::new("a`b".into(), &["bt1", "bt2"]);
        let df = DataFrame::new_infer_height(vec![
            Column::from(id_col),
            Column::from(q_col),
            Column::from(apos_col),
            Column::from(bt_col),
        ])
        .map_err(Error::io_from)?;
        let context = SQLContext::new();
        context.register("t", df.lazy());
        let mut connection = Connection::new("polars://boundaries", context).await?;

        // 1. Boundary i64, u64, i128, u128, Decimal scalars execute cleanly
        let mut res = TypedConnection::query_refs(
            &mut connection,
            "SELECT ? AS min_i64, ? AS max_u64, ? AS mid_u64, ? AS min_i128, ? AS max_i128, ? AS big_u128, ? AS dec_max, ? AS dec_min, ? AS dec_i64_min FROM t LIMIT 1",
            &[
                ValueRef::I64(i64::MIN),
                ValueRef::U64(u64::MAX),
                ValueRef::U64(i64::MAX.cast_unsigned() + 1),
                ValueRef::I128(i128::MIN),
                ValueRef::I128(i128::MAX),
                ValueRef::U128(u128::from(u64::MAX) + 1),
                ValueRef::Decimal(Decimal::MAX),
                ValueRef::Decimal(Decimal::MIN),
                ValueRef::Decimal(Decimal::from(i64::MIN)),
            ],
        )
        .await?;
        let row = res.next().await?.expect("boundary scalar row");
        assert_eq!(row.get_ref(0)?, ValueRef::I64(i64::MIN));
        assert_eq!(row.get_ref(1)?, ValueRef::U64(u64::MAX));
        assert_eq!(row.get_ref(2)?, ValueRef::U64(i64::MAX.cast_unsigned() + 1));
        assert_eq!(row.get::<&str>(3)?, i128::MIN.to_string());
        assert_eq!(row.get::<&str>(4)?, i128::MAX.to_string());
        assert_eq!(row.get::<&str>(5)?, (u128::from(u64::MAX) + 1).to_string());
        assert_eq!(row.get::<&str>(6)?, Decimal::MAX.to_string());
        assert_eq!(row.get::<&str>(7)?, Decimal::MIN.to_string());
        assert_eq!(row.get_ref(8)?, ValueRef::I64(i64::MIN));
        drop(res);

        // 2. Backtick identifiers and dollar-quoted strings with embedded '?' and '\''
        let mut bt_res = TypedConnection::query_refs(
            &mut connection,
            "SELECT `col?`, `a'b`, `a``b`, $$?$$ AS d1, $$O'Brien$$ AS d2, $tag$?'keep'$tag$ AS d3, 'keep?' AS d4, ? AS bound FROM t WHERE id = ?",
            &[ValueRef::Str("ok"), ValueRef::I64(2)],
        )
        .await?;
        let bt_row = bt_res.next().await?.expect("backtick & dollar-quote row");
        assert_eq!(bt_row.get::<&str>(0)?, "q2");
        assert_eq!(bt_row.get::<&str>(1)?, "ap2");
        assert_eq!(bt_row.get::<&str>(2)?, "bt2");
        assert_eq!(bt_row.get::<&str>(3)?, "?");
        assert_eq!(bt_row.get::<&str>(4)?, "O'Brien");
        assert_eq!(bt_row.get::<&str>(5)?, "?'keep'");
        assert_eq!(bt_row.get::<&str>(6)?, "keep?");
        assert_eq!(bt_row.get::<&str>(7)?, "ok");
        assert!(bt_res.next().await?.is_none());
        drop(bt_res);

        TypedConnection::close(&mut connection).await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_polars_executes_mixed_numeric_arrays() -> Result<()> {
        let id_col = Series::new("id".into(), &[1i64]);
        let df = DataFrame::new_infer_height(vec![Column::from(id_col)]).map_err(Error::io_from)?;
        let context = SQLContext::new();
        context.register("t", df.lazy());
        let mut connection = Connection::new("polars://arrays", context).await?;

        let f64_arr = vec![
            Value::F64(1.0),
            Value::F64(f64::NAN),
            Value::F64(f64::INFINITY),
            Value::F64(f64::NEG_INFINITY),
            Value::Null,
        ];
        let f32_arr = vec![
            Value::F32(1.5),
            Value::F32(f32::NAN),
            Value::F32(f32::INFINITY),
            Value::Null,
        ];
        let i64_arr = vec![
            Value::I64(i64::MIN),
            Value::I64(0),
            Value::I64(i64::MAX),
            Value::Null,
        ];
        let u64_arr = vec![
            Value::U64(0),
            Value::U64(42),
            Value::U64(u64::MAX),
            Value::Null,
        ];
        let mixed_int_arr = vec![Value::I64(-1), Value::U64(u64::MAX)];
        let mixed_float_arr = vec![Value::F32(1.0), Value::F64(f64::NAN)];

        let mut arr_res = TypedConnection::query_refs(
            &mut connection,
            "SELECT ? AS f64s, ? AS f32s, ? AS i64s, ? AS u64s, ? AS i128s, ? AS mf FROM t LIMIT 1",
            &[
                ValueRef::Array(&f64_arr),
                ValueRef::Array(&f32_arr),
                ValueRef::Array(&i64_arr),
                ValueRef::Array(&u64_arr),
                ValueRef::Array(&mixed_int_arr),
                ValueRef::Array(&mixed_float_arr),
            ],
        )
        .await?;
        let arr_row = arr_res.next().await?.expect("array row");

        assert!(matches!(
            arr_row.get_ref(0)?,
            ValueRef::Array(got)
                if got.len() == 5
                    && got.first() == Some(&Value::F64(1.0))
                    && matches!(got.get(1), Some(Value::F64(v)) if v.is_nan())
                    && matches!(got.get(2), Some(Value::F64(v)) if v.is_infinite() && v.is_sign_positive())
                    && matches!(got.get(3), Some(Value::F64(v)) if v.is_infinite() && v.is_sign_negative())
                    && got.get(4) == Some(&Value::Null)
        ));

        assert!(matches!(
            arr_row.get_ref(1)?,
            ValueRef::Array(got)
                if got.len() == 4
                    && got.first() == Some(&Value::F32(1.5))
                    && matches!(got.get(1), Some(Value::F32(v)) if v.is_nan())
                    && matches!(got.get(2), Some(Value::F32(v)) if v.is_infinite() && v.is_sign_positive())
                    && got.get(3) == Some(&Value::Null)
        ));

        assert_eq!(arr_row.get_ref(2)?, ValueRef::Array(&i64_arr));
        assert_eq!(arr_row.get_ref(3)?, ValueRef::Array(&u64_arr));
        assert_eq!(
            arr_row.get_ref(4)?,
            ValueRef::Array(&[
                Value::String("-1".to_string()),
                Value::String(u64::MAX.to_string()),
            ])
        );
        assert!(matches!(
            arr_row.get_ref(5)?,
            ValueRef::Array(got)
                if got.first() == Some(&Value::F64(1.0))
                    && matches!(got.get(1), Some(Value::F64(v)) if v.is_nan())
        ));
        drop(arr_res);

        TypedConnection::close(&mut connection).await?;
        Ok(())
    }

    #[test]
    fn test_substitute_params_negative_after_minus() -> Result<()> {
        use rust_decimal::Decimal;

        // Every bare negative numeric literal immediately following `-` must be separated
        // by a space so `-` + `-` never merges into a `--` SQL line comment.
        assert_eq!(
            substitute_params("SELECT -? FROM t", &[ValueRef::I8(-1)])?,
            "SELECT - -1 FROM t"
        );
        assert_eq!(
            substitute_params("SELECT -? FROM t", &[ValueRef::I16(-2)])?,
            "SELECT - -2 FROM t"
        );
        assert_eq!(
            substitute_params("SELECT -? FROM t", &[ValueRef::I32(-3)])?,
            "SELECT - -3 FROM t"
        );
        assert_eq!(
            substitute_params("SELECT -? FROM t", &[ValueRef::I64(-5)])?,
            "SELECT - -5 FROM t"
        );
        assert_eq!(
            substitute_params("SELECT -? FROM t", &[ValueRef::I128(-7)])?,
            "SELECT - -7 FROM t"
        );
        assert_eq!(
            substitute_params("SELECT -? FROM t", &[ValueRef::F32(-1.5)])?,
            "SELECT - -1.5 FROM t"
        );
        assert_eq!(
            substitute_params("SELECT -? FROM t", &[ValueRef::F32(-0.0)])?,
            "SELECT - -0.0 FROM t"
        );
        assert_eq!(
            substitute_params("SELECT -? FROM t", &[ValueRef::F64(-2.5)])?,
            "SELECT - -2.5 FROM t"
        );
        assert_eq!(
            substitute_params("SELECT -? FROM t", &[ValueRef::F64(-0.0)])?,
            "SELECT - -0.0 FROM t"
        );
        assert_eq!(
            substitute_params(
                "SELECT -? FROM t",
                &[ValueRef::Decimal(Decimal::new(-125, 2))]
            )?,
            "SELECT - -1.25 FROM t"
        );

        // WHERE clause and multi-line arithmetic expressions
        assert_eq!(
            substitute_params("SELECT id FROM t WHERE id = -?", &[ValueRef::I64(-5)])?,
            "SELECT id FROM t WHERE id = - -5"
        );
        assert_eq!(
            substitute_params("SELECT 10-?\nFROM t", &[ValueRef::I64(-5)])?,
            "SELECT 10- -5\nFROM t"
        );
        assert_eq!(
            substitute_params("SELECT 10-?+1\nFROM t", &[ValueRef::I64(-5)])?,
            "SELECT 10- -5+1\nFROM t"
        );
        assert_eq!(
            substitute_params("SELECT ?-? FROM t", &[ValueRef::I64(10), ValueRef::I64(-5)])?,
            "SELECT 10- -5 FROM t"
        );

        // Positive values, CAST-wrapped values, and already-spaced `-` do not get an extra space
        assert_eq!(
            substitute_params("SELECT 10-? FROM t", &[ValueRef::I64(5)])?,
            "SELECT 10-5 FROM t"
        );
        assert_eq!(
            substitute_params("SELECT -? FROM t", &[ValueRef::I64(i64::MIN)])?,
            "SELECT -CAST('-9223372036854775808' AS BIGINT) FROM t"
        );
        assert_eq!(
            substitute_params("SELECT 10 - ? FROM t", &[ValueRef::I64(-5)])?,
            "SELECT 10 - -5 FROM t"
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_polars_executes_negative_params_after_minus() -> Result<()> {
        use rust_decimal::Decimal;

        let ids = Series::new("id".into(), &[5i64, 10i64]);
        let df = DataFrame::new_infer_height(vec![Column::from(ids)]).map_err(Error::io_from)?;
        let context = SQLContext::new();
        context.register("t", df.lazy());
        let mut connection = Connection::new("polars://neg_minus", context).await?;

        // Single-line `SELECT -?` with negative int, float (including -0.0), and decimal
        let mut res = TypedConnection::query_refs(
            &mut connection,
            "SELECT -? AS ni, -? AS nf32, -? AS nzero32, -? AS nf64, -? AS nzero64, -? AS ndec FROM t LIMIT 1",
            &[
                ValueRef::I64(-5),
                ValueRef::F32(-1.5),
                ValueRef::F32(-0.0),
                ValueRef::F64(-2.5),
                ValueRef::F64(-0.0),
                ValueRef::Decimal(Decimal::new(-125, 2)),
            ],
        )
        .await?;
        let row = res.next().await?.expect("unary minus row");
        assert_eq!(row.get::<i64>(0)?, 5);
        assert!((row.get::<f64>(1)? - 1.5).abs() < f64::EPSILON);
        assert!((row.get::<f64>(2)? - 0.0).abs() < f64::EPSILON);
        assert!((row.get::<f64>(3)? - 2.5).abs() < f64::EPSILON);
        assert!((row.get::<f64>(4)? - 0.0).abs() < f64::EPSILON);
        assert!((row.get::<f64>(5)? - 1.25).abs() < f64::EPSILON);
        drop(res);

        // `WHERE id = -?` with negative integer
        let mut where_res = TypedConnection::query_refs(
            &mut connection,
            "SELECT id FROM t WHERE id = -?",
            &[ValueRef::I64(-5)],
        )
        .await?;
        let where_row = where_res.next().await?.expect("matching id row");
        assert_eq!(where_row.get::<i64>(0)?, 5);
        assert!(where_res.next().await?.is_none());
        drop(where_res);

        // Multi-line `SELECT 10-?\nFROM t` must evaluate to 15 (not silently comment out `-5`)
        let mut ml_int = TypedConnection::query_refs(
            &mut connection,
            "SELECT 10-?\nFROM t LIMIT 1",
            &[ValueRef::I64(-5)],
        )
        .await?;
        let ml_int_row = ml_int.next().await?.expect("multiline int row");
        assert_eq!(ml_int_row.get::<i64>(0)?, 15);
        drop(ml_int);

        // Multi-line `SELECT 10-?+1\nFROM t` must evaluate to 16
        let mut ml_expr = TypedConnection::query_refs(
            &mut connection,
            "SELECT 10-?+1\nFROM t LIMIT 1",
            &[ValueRef::I64(-5)],
        )
        .await?;
        let ml_expr_row = ml_expr.next().await?.expect("multiline expr row");
        assert_eq!(ml_expr_row.get::<i64>(0)?, 16);
        drop(ml_expr);

        // Multi-line `SELECT 10.0-?\nFROM t` with negative float, -0.0, and negative decimal
        let mut ml_f64 = TypedConnection::query_refs(
            &mut connection,
            "SELECT 10.0-?\nFROM t LIMIT 1",
            &[ValueRef::F64(-2.5)],
        )
        .await?;
        assert!((ml_f64.next().await?.expect("row").get::<f64>(0)? - 12.5).abs() < f64::EPSILON);
        drop(ml_f64);

        let mut ml_neg_zero = TypedConnection::query_refs(
            &mut connection,
            "SELECT 10.0-?\nFROM t LIMIT 1",
            &[ValueRef::F64(-0.0)],
        )
        .await?;
        assert!(
            (ml_neg_zero.next().await?.expect("row").get::<f64>(0)? - 10.0).abs() < f64::EPSILON
        );
        drop(ml_neg_zero);

        let mut ml_dec = TypedConnection::query_refs(
            &mut connection,
            "SELECT 10.0-?\nFROM t LIMIT 1",
            &[ValueRef::Decimal(Decimal::new(-125, 2))],
        )
        .await?;
        assert!((ml_dec.next().await?.expect("row").get::<f64>(0)? - 11.25).abs() < f64::EPSILON);
        drop(ml_dec);

        TypedConnection::close(&mut connection).await?;
        Ok(())
    }

    #[test]
    fn non_numeric_values_cannot_be_cast_as_numbers() {
        assert!(
            write_cast_numeric(
                &ValueRef::Str("abc"),
                NumericCastType::BigInt,
                &mut String::new()
            )
            .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_rejects_polars_file_reading_table_functions() -> Result<()> {
        let context = SQLContext::new();
        let ids = Series::new("id".into(), &[1i64]);
        let df = DataFrame::new_infer_height(vec![Column::from(ids)]).map_err(Error::io_from)?;
        context.register("t", df.lazy());
        let mut connection = Connection::new("polars://test", context).await?;

        for sql in [
            "SELECT * FROM read_csv('/etc/passwd')",
            "SELECT * FROM READ_PARQUET('http://169.254.169.254/latest/meta-data/')",
            "SELECT * FROM read_ipc('\\\\attacker\\share\\f')",
            "SELECT * FROM read_json('secret.json')",
            "WITH x AS (SELECT * FROM read_csv('a.csv')) SELECT * FROM x",
            "SELECT * FROM t JOIN read_parquet('b.parquet') ON true",
        ] {
            assert!(
                TypedConnection::query_refs(&mut connection, sql, &[])
                    .await
                    .is_err(),
                "expected table function SQL to be rejected: {sql}"
            );
        }
        // Normal SQL against registered tables still works
        let mut qr = TypedConnection::query_refs(&mut connection, "SELECT id FROM t", &[]).await?;
        assert_eq!(qr.next().await?.expect("row").get::<i64>(0)?, 1);
        drop(qr);
        TypedConnection::close(&mut connection).await?;
        Ok(())
    }
}
