use crate::metadata;
use crate::results::ClickHouseQueryResult;
use clickhouse::Client;
use jiff::tz::Offset;
use rsql_driver::{
    DynConnectionRef, Error, Metadata, Result, TypedConnection, Value, ValueRef, percent_decode,
    redact_url, validate_http_scheme,
};
use sqlparser::dialect::{ClickHouseDialect, Dialect};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::future::{Future, ready};
use std::sync::Arc;
use std::time::Duration;
use url::Url;

const PACKAGE_NAME: &str = env!("CARGO_PKG_NAME");
const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

pub struct Connection {
    url: String,
    client: Client,
    timeout: Duration,
}

impl Connection {
    /// Create a connection from a `ClickHouse` URL.
    ///
    /// # Errors
    /// Returns an error if the URL or a connection parameter is invalid.
    pub fn new(url: &str) -> Result<Self> {
        let parsed_url = Url::parse(url).map_err(|error| Error::invalid_url(error.to_string()))?;
        let parameters: HashMap<String, String> = parsed_url.query_pairs().into_owned().collect();

        let host = parsed_url.host_str().unwrap_or("localhost");
        let username = percent_decode(parsed_url.username());
        let password = parsed_url
            .password()
            .map(|pw| percent_decode(pw).into_owned());
        let database = percent_decode(parsed_url.path().trim_start_matches('/'));

        let scheme =
            validate_http_scheme(parameters.get("scheme").map_or("https", String::as_str))?;
        let default_port = if scheme == "https" { 8443 } else { 8123 };
        let port = parsed_url.port().unwrap_or(default_port);
        #[cfg(not(any(
            feature = "tls-native-tls",
            feature = "tls-rustls-aws-lc-rs",
            feature = "tls-rustls-ring"
        )))]
        if scheme == "https" {
            return Err(Error::connection(
                "TLS requested (scheme=https) but rsql_driver_clickhouse was compiled without a TLS feature; enable tls-native-tls, tls-rustls-aws-lc-rs, or tls-rustls-ring",
            ));
        }
        let client_url = format!("{scheme}://{host}:{port}");

        if parameters.contains_key("access_token") && (!username.is_empty() || password.is_some()) {
            return Err(Error::invalid_url(
                "ClickHouse URL cannot combine access_token with username or password",
            ));
        }

        let mut client = Client::default()
            .with_product_info(PACKAGE_NAME, PACKAGE_VERSION)
            .with_url(client_url);

        if !username.is_empty() {
            client = client.with_user(username.as_ref());
        }

        if let Some(pwd) = password {
            client = client.with_password(pwd);
        }

        if let Some(jwt) = parameters.get("access_token") {
            client = client.with_access_token(jwt.clone());
        }

        if !database.is_empty() {
            client = client.with_database(database.as_ref());
        }

        let explicit_timeout = match parameters.get("timeout") {
            Some(raw) => {
                let secs: u64 = raw.parse().map_err(|error| {
                    Error::invalid_url(format!("invalid ClickHouse timeout '{raw}': {error}"))
                })?;
                if secs == 0 {
                    return Err(Error::invalid_url(
                        "ClickHouse timeout must be greater than 0 seconds",
                    ));
                }
                Some(Duration::from_secs(secs))
            }
            None => None,
        };
        if let Some(explicit) = explicit_timeout {
            client = client.with_setting("max_execution_time", explicit.as_secs().to_string());
        }
        let timeout = explicit_timeout.unwrap_or(DEFAULT_REQUEST_TIMEOUT);

        Ok(Self {
            url: url.to_string(),
            client,
            timeout,
        })
    }

    fn build_query(&self, sql: &str, params: &[ValueRef<'_>]) -> Result<clickhouse::query::Query> {
        if params.is_empty() {
            return Ok(self.client.query_raw(sql));
        }
        if params.iter().any(value_ref_contains_map) {
            let rendered = render_clickhouse_sql_with_params(sql, params)?;
            return Ok(self.client.query_raw(&rendered));
        }
        let escaped = escape_clickhouse_query_literals(sql);
        let mut query = self.client.query(escaped.as_ref());
        for value in params {
            query = bind_clickhouse_value(query, value);
        }
        Ok(query)
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = ClickHouseQueryResult;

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
        let query = self.build_query(sql, params)?;
        tokio::time::timeout(self.timeout, query.execute())
            .await
            .map_err(|_elapsed| Error::cancelled("ClickHouse query timed out"))?
            .map_err(Error::io_from)?;
        Ok(0)
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let query = self.build_query(sql, params)?;
        let cursor = query
            .fetch_bytes("RowBinaryWithNamesAndTypes")
            .map_err(Error::io_from)?;
        tokio::time::timeout(
            self.timeout,
            ClickHouseQueryResult::from_cursor(cursor, self.timeout),
        )
        .await
        .map_err(|_elapsed| Error::cancelled("ClickHouse query timed out"))?
    }

    fn close(&mut self) -> impl Future<Output = Result<()>> + Send {
        ready(Ok(()))
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = metadata::get_metadata(&mut DynConnectionRef(self)).await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(ClickHouseDialect {})
    }
}

fn scan_clickhouse_span(bytes: &[u8], i: usize) -> Option<usize> {
    let &b = bytes.get(i)?;
    match b {
        b'\'' | b'"' | b'`' => {
            let quote = b;
            let mut j = i + 1;
            while let Some(&c) = bytes.get(j) {
                if c == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                if c == quote {
                    if bytes.get(j + 1) == Some(&quote) {
                        j += 2;
                        continue;
                    }
                    j += 1;
                    break;
                }
                j += 1;
            }
            Some(j)
        }
        b'-' if bytes.get(i + 1) == Some(&b'-') => Some(scan_to_newline(bytes, i + 2)),
        b'/' if bytes.get(i + 1) == Some(&b'/') => Some(scan_to_newline(bytes, i + 2)),
        b'#' => Some(scan_to_newline(bytes, i + 1)),
        b'$' => {
            let prev_is_ident = i
                .checked_sub(1)
                .and_then(|idx| bytes.get(idx))
                .is_some_and(|&prev| prev.is_ascii_alphanumeric() || prev == b'_' || prev >= 0x80);
            if prev_is_ident {
                None
            } else {
                parse_dollar_quote_end(bytes, i)
            }
        }
        b'/' if bytes.get(i + 1) == Some(&b'*') => {
            let mut j = i + 2;
            let mut depth = 1usize;
            while j < bytes.len() && depth > 0 {
                if bytes.get(j..j + 2) == Some(b"/*") {
                    depth += 1;
                    j += 2;
                } else if bytes.get(j..j + 2) == Some(b"*/") {
                    depth -= 1;
                    j += 2;
                } else {
                    j += 1;
                }
            }
            Some(j)
        }
        _ => None,
    }
}

fn scan_to_newline(bytes: &[u8], mut j: usize) -> usize {
    while let Some(&c) = bytes.get(j) {
        j += 1;
        if c == b'\n' {
            break;
        }
    }
    j
}

/// Doubles `?` inside SQL string literals, quoted identifiers, and comments so `clickhouse`'s
/// `SqlBuilder` emits them as literal `?` characters instead of bind placeholders or `?fields`.
fn escape_clickhouse_query_literals(sql: &str) -> Cow<'_, str> {
    if !sql.contains('?') {
        return Cow::Borrowed(sql);
    }

    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + 8);
    let mut modified = false;
    let mut last_copied = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if let Some(end) = scan_clickhouse_span(bytes, i) {
            if let Some(segment) = sql.get(i..end)
                && segment.contains('?')
            {
                if let Some(prefix) = sql.get(last_copied..i) {
                    out.push_str(prefix);
                }
                for ch in segment.chars() {
                    out.push(ch);
                    if ch == '?' {
                        out.push('?');
                    }
                }
                modified = true;
                last_copied = end;
            }
            i = end;
        } else {
            i += 1;
        }
    }

    if modified {
        if let Some(tail) = sql.get(last_copied..) {
            out.push_str(tail);
        }
        Cow::Owned(out)
    } else {
        Cow::Borrowed(sql)
    }
}

fn value_contains_map(value: &Value) -> bool {
    match value {
        Value::Map(_) => true,
        Value::Array(items) => items.iter().any(value_contains_map),
        _ => false,
    }
}

fn value_ref_contains_map(value: &ValueRef<'_>) -> bool {
    match value {
        ValueRef::Map(_) => true,
        ValueRef::Array(items) => items.iter().any(value_contains_map),
        _ => false,
    }
}

fn format_timestamp_utc(ts: jiff::Timestamp) -> String {
    Offset::UTC
        .to_datetime(ts)
        .to_string()
        .replacen('T', " ", 1)
}

fn write_clickhouse_string(out: &mut String, s: &str) {
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\0' => out.push_str("\\0"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
}

fn write_clickhouse_bytes(out: &mut String, bytes: &[u8]) {
    out.push_str("X'");
    for b in bytes {
        write!(out, "{b:02x}").unwrap_or_default();
    }
    out.push('\'');
}

fn write_clickhouse_f64(out: &mut String, value: f64) {
    if value.is_nan() {
        out.push_str("nan");
    } else if value.is_infinite() {
        if value.is_sign_negative() {
            out.push_str("-inf");
        } else {
            out.push_str("inf");
        }
    } else {
        write!(out, "{value}").unwrap_or_default();
    }
}

fn write_clickhouse_value_ref(out: &mut String, value: &ValueRef<'_>) {
    match value {
        ValueRef::Null => out.push_str("NULL"),
        ValueRef::Bool(v) => out.push_str(if *v { "true" } else { "false" }),
        ValueRef::I8(v) => write!(out, "{v}").unwrap_or_default(),
        ValueRef::I16(v) => write!(out, "{v}").unwrap_or_default(),
        ValueRef::I32(v) => write!(out, "{v}").unwrap_or_default(),
        ValueRef::I64(v) => write!(out, "{v}").unwrap_or_default(),
        ValueRef::I128(v) => write!(out, "{v}::Int128").unwrap_or_default(),
        ValueRef::U8(v) => write!(out, "{v}").unwrap_or_default(),
        ValueRef::U16(v) => write!(out, "{v}").unwrap_or_default(),
        ValueRef::U32(v) => write!(out, "{v}").unwrap_or_default(),
        ValueRef::U64(v) => write!(out, "{v}").unwrap_or_default(),
        ValueRef::U128(v) => write!(out, "{v}::UInt128").unwrap_or_default(),
        ValueRef::F32(v) => write_clickhouse_f64(out, f64::from(*v)),
        ValueRef::F64(v) => write_clickhouse_f64(out, *v),
        ValueRef::Str(v) | ValueRef::Json(v) => write_clickhouse_string(out, v),
        ValueRef::Bytes(v) => write_clickhouse_bytes(out, v),
        ValueRef::DateTime(dt) => {
            let formatted = dt.to_string().replacen('T', " ", 1);
            write_clickhouse_string(out, &formatted);
        }
        ValueRef::Timestamp(ts) => {
            let formatted = format_timestamp_utc(*ts);
            write_clickhouse_string(out, &formatted);
        }
        ValueRef::Array(items) => {
            out.push('[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_clickhouse_value_ref(out, &item.as_ref());
            }
            out.push(']');
        }
        ValueRef::Map(entries) => {
            out.push_str("map(");
            for (idx, (k, v)) in entries.iter().enumerate() {
                if idx > 0 {
                    out.push_str(", ");
                }
                write_clickhouse_value_ref(out, &k.as_ref());
                out.push_str(", ");
                write_clickhouse_value_ref(out, &v.as_ref());
            }
            out.push(')');
        }
        other => write_clickhouse_string(out, &other.to_string()),
    }
}

/// Renders SQL with ClickHouse literals directly for queries containing `Map` parameters (which
/// `clickhouse::sql::SqlSerializer` rejects because `SerializeMap = Impossible`).
fn render_clickhouse_sql_with_params(sql: &str, params: &[ValueRef<'_>]) -> Result<String> {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len() + params.len() * 16);
    let mut last_copied = 0usize;
    let mut param_idx = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if let Some(end) = scan_clickhouse_span(bytes, i) {
            i = end;
            continue;
        }
        if bytes.get(i) == Some(&b'?') {
            if let Some(prefix) = sql.get(last_copied..i) {
                out.push_str(prefix);
            }
            let Some(param) = params.get(param_idx) else {
                return Err(Error::query(format!(
                    "ClickHouse query has more '?' placeholders than bound parameters ({})",
                    params.len()
                )));
            };
            write_clickhouse_value_ref(&mut out, param);
            param_idx += 1;
            last_copied = i + 1;
        }
        i += 1;
    }

    if param_idx != params.len() {
        return Err(Error::query(format!(
            "ClickHouse query bound {} parameters, but only {param_idx} '?' placeholders were found",
            params.len()
        )));
    }
    if let Some(tail) = sql.get(last_copied..) {
        out.push_str(tail);
    }
    Ok(out)
}

struct ClickHouseBytes<'a>(&'a [u8]);

impl serde::Serialize for ClickHouseBytes<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_bytes(self.0)
    }
}

struct ClickHouseValue<'a>(&'a Value);

impl serde::Serialize for ClickHouseValue<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        use serde::ser::{SerializeMap, SerializeSeq};
        match self.0 {
            Value::Null => serializer.serialize_none(),
            Value::Bool(v) => serializer.serialize_bool(*v),
            Value::I8(v) => serializer.serialize_i8(*v),
            Value::I16(v) => serializer.serialize_i16(*v),
            Value::I32(v) => serializer.serialize_i32(*v),
            Value::I64(v) => serializer.serialize_i64(*v),
            Value::I128(v) => serializer.serialize_i128(*v),
            Value::U8(v) => serializer.serialize_u8(*v),
            Value::U16(v) => serializer.serialize_u16(*v),
            Value::U32(v) => serializer.serialize_u32(*v),
            Value::U64(v) => serializer.serialize_u64(*v),
            Value::U128(v) => serializer.serialize_u128(*v),
            Value::F32(v) => serializer.serialize_f32(*v),
            Value::F64(v) => serializer.serialize_f64(*v),
            Value::String(v) => serializer.serialize_str(v),
            Value::Bytes(v) => serializer.serialize_bytes(v),
            Value::DateTime(dt) => serializer.serialize_str(&dt.to_string().replacen('T', " ", 1)),
            Value::Timestamp(ts) => serializer.serialize_str(&format_timestamp_utc(*ts)),
            Value::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&ClickHouseValue(item))?;
                }
                seq.end()
            }
            Value::Map(entries) => {
                let mut map = serializer.serialize_map(Some(entries.len()))?;
                for (k, v) in entries.as_ref() {
                    map.serialize_entry(&ClickHouseValue(k), &ClickHouseValue(v))?;
                }
                map.end()
            }
            other => serializer.serialize_str(&other.to_string()),
        }
    }
}

fn parse_dollar_quote_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut tag_end = start + 1;
    while let Some(&c) = bytes.get(tag_end) {
        if c == b'$' {
            let tag = bytes.get(start..=tag_end)?;
            let mut search = tag_end + 1;
            while search + tag.len() <= bytes.len() {
                if bytes.get(search..search + tag.len()) == Some(tag) {
                    return Some(search + tag.len());
                }
                search += 1;
            }
            return Some(bytes.len());
        }
        if !(c.is_ascii_alphanumeric() || c == b'_') {
            return None;
        }
        tag_end += 1;
    }
    None
}

fn bind_clickhouse_value(
    query: clickhouse::query::Query,
    value: &ValueRef<'_>,
) -> clickhouse::query::Query {
    match value {
        ValueRef::Null => query.bind(Option::<&str>::None),
        ValueRef::Bool(v) => query.bind(*v),
        ValueRef::I8(v) => query.bind(*v),
        ValueRef::I16(v) => query.bind(*v),
        ValueRef::I32(v) => query.bind(*v),
        ValueRef::I64(v) => query.bind(*v),
        ValueRef::I128(v) => query.bind(*v),
        ValueRef::U8(v) => query.bind(*v),
        ValueRef::U16(v) => query.bind(*v),
        ValueRef::U32(v) => query.bind(*v),
        ValueRef::U64(v) => query.bind(*v),
        ValueRef::U128(v) => query.bind(*v),
        ValueRef::F32(v) => query.bind(*v),
        ValueRef::F64(v) => query.bind(*v),
        ValueRef::Str(v) | ValueRef::Json(v) => query.bind(*v),
        ValueRef::Bytes(v) => query.bind(ClickHouseBytes(v)),
        ValueRef::DateTime(dt) => query.bind(dt.to_string().replacen('T', " ", 1)),
        ValueRef::Timestamp(ts) => query.bind(format_timestamp_utc(*ts)),
        ValueRef::Array(items) => {
            let wrapped: Vec<ClickHouseValue<'_>> = items.iter().map(ClickHouseValue).collect();
            query.bind(wrapped)
        }
        ValueRef::Map(entries) => {
            let wrapped: Vec<(ClickHouseValue<'_>, ClickHouseValue<'_>)> = entries
                .iter()
                .map(|(k, v)| (ClickHouseValue(k), ClickHouseValue(v)))
                .collect();
            query.bind(wrapped)
        }
        _ => query.bind(value.to_string()),
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .field("client", &"<ClickHouse Client>")
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::test_helpers::{
        read_http_request, write_header, write_http_response, write_str,
    };
    use jiff::civil::{Date, DateTime, Time};
    use rsql_driver::{QueryResultExt, RowExt, TypedConnection, TypedConnectionExt};
    use rust_decimal::Decimal;
    use tokio::net::TcpListener;
    use uuid::Uuid;

    #[test]
    fn test_connection_new_variants() -> Result<()> {
        let url = "clickhouse://user:supersecret@localhost:8123/database?scheme=http";
        let connection = Connection::new(url)?;
        assert_eq!(connection.url(), url);
        let debug = format!("{connection:?}");
        assert!(debug.contains("Connection"));
        assert!(debug.contains("<ClickHouse Client>"));
        assert!(!debug.contains("supersecret"));
        assert!(connection.dialect().is::<ClickHouseDialect>());

        // Invalid scheme values must be rejected
        assert!(Connection::new("clickhouse://localhost:8123?scheme=ftp").is_err());
        assert!(Connection::new("clickhouse://localhost:8123?scheme=http://evil.com#").is_err());

        // Combining user/password with access_token must return Err instead of panicking
        for conflicting in [
            "clickhouse://user:pass@localhost:8123/db?scheme=http&access_token=jwt",
            "clickhouse://user@localhost:8123/db?scheme=http&access_token=jwt",
            "clickhouse://:pass@localhost:8123/db?scheme=http&access_token=jwt",
        ] {
            assert!(
                Connection::new(conflicting).is_err(),
                "expected error for conflicting auth: {conflicting}"
            );
        }

        assert!(Connection::new("://invalid-url").is_err());
        Ok(())
    }

    #[test]
    fn test_escape_clickhouse_query_literals() {
        assert!(matches!(
            escape_clickhouse_query_literals("SELECT 1 WHERE a = ?"),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            escape_clickhouse_query_literals(
                "SELECT 'what?', 'a??b', '?fields', `col?`, ? FROM t -- ?fields\n // ?slash\n /* a??b */ WHERE b = ?"
            ),
            "SELECT 'what??', 'a????b', '??fields', `col??`, ? FROM t -- ??fields\n // ??slash\n /* a????b */ WHERE b = ?"
        );
    }

    #[test]
    fn test_clickhouse_map_and_timestamp_literal_rendering() -> Result<()> {
        let mut inner = indexmap::IndexMap::new();
        inner.insert(Value::String("a'b".to_string()), Value::I32(1));
        let nested_arr = [Value::map(inner.clone())];
        let ts = jiff::Timestamp::from_second(1_705_314_600)
            .map_err(|error| Error::conversion(error.to_string()))?;

        let rendered = render_clickhouse_sql_with_params(
            "SELECT ?, ?, ? // ?comment",
            &[
                ValueRef::Map(&inner),
                ValueRef::Array(&nested_arr),
                ValueRef::Timestamp(ts),
            ],
        )?;
        assert_eq!(
            rendered,
            "SELECT map('a\\'b', 1), [map('a\\'b', 1)], '2024-01-15 10:30:00' // ?comment"
        );
        assert_eq!(format_timestamp_utc(ts), "2024-01-15 10:30:00");
        Ok(())
    }

    #[tokio::test]
    async fn test_clickhouse_raw_and_escaped_literal_binding_wire_sql() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server = tokio::spawn(async move {
            let mut captured = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let req = read_http_request(&mut socket).await;
                captured.push(req);
                write_http_response(&mut socket, "200 OK", &[]).await;
            }
            captured
        });

        let url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut connection = Connection::new(&url)?;

        // 1. Parameterless query uses query_raw so `?`, `??`, and `?fields` stay verbatim
        let raw_sql = "SELECT 'what?', 'a??b', '?fields' -- ?";
        connection.execute_refs(raw_sql, &[]).await?;

        // 2. Parameterized query preserves literals/comments and serializes Bytes/I128/U128 natively
        let param_sql = "SELECT 'what?', 'a??b', '?fields', ?, ?, ? -- ?fields";
        let params = [
            ValueRef::Bytes(b"hi"),
            ValueRef::I128(-5),
            ValueRef::U128(9),
        ];
        connection.execute_refs(param_sql, &params).await?;

        let captured = server.await.map_err(|error| Error::io(error.to_string()))?;
        assert!(
            captured[0].contains("SELECT 'what?', 'a??b', '?fields' -- ?"),
            "raw SQL mangled: {}",
            captured[0]
        );
        assert!(
            captured[1].contains(
                "SELECT 'what?', 'a??b', '?fields', X'6869', -5::Int128, 9::UInt128 -- ?fields"
            ),
            "parameterized SQL unexpected: {}",
            captured[1]
        );
        Ok(())
    }

    #[cfg(any(
        feature = "tls-native-tls",
        feature = "tls-rustls-aws-lc-rs",
        feature = "tls-rustls-ring"
    ))]
    #[test]
    fn test_connection_default_https_with_tls_feature() -> Result<()> {
        let jwt_conn =
            Connection::new("clickhouse://localhost:8123/database?access_token=jwt_secret")?;
        assert_eq!(
            jwt_conn.url(),
            "clickhouse://localhost:8123/database?access_token=jwt_secret"
        );
        assert!(!format!("{jwt_conn:?}").contains("jwt_secret"));

        let minimal = Connection::new("clickhouse://localhost")?;
        assert_eq!(minimal.url(), "clickhouse://localhost");

        let no_host = Connection::new("clickhouse:///mydb")?;
        assert_eq!(no_host.url(), "clickhouse:///mydb");
        Ok(())
    }

    #[cfg(not(any(
        feature = "tls-native-tls",
        feature = "tls-rustls-aws-lc-rs",
        feature = "tls-rustls-ring"
    )))]
    #[test]
    fn test_connection_default_https_fails_closed_without_tls_feature() -> Result<()> {
        let jwt_conn = Connection::new(
            "clickhouse://localhost:8123/database?scheme=http&access_token=jwt_secret",
        )?;
        assert!(!format!("{jwt_conn:?}").contains("jwt_secret"));
        assert!(Connection::new("clickhouse://localhost").is_err());
        assert!(Connection::new("clickhouse:///mydb").is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_connection_close() -> Result<()> {
        let mut connection = Connection::new("clickhouse://localhost:8123?scheme=http")?;
        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_refs_all_value_types_and_error() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server = tokio::spawn(async move {
            // Request 1: 200 OK
            let (mut socket, _) = listener.accept().await.expect("accept 1");
            let _req = read_http_request(&mut socket).await;
            write_http_response(&mut socket, "200 OK", &[]).await;

            // Request 2: 500 error
            let (mut socket, _) = listener.accept().await.expect("accept 2");
            let _req = read_http_request(&mut socket).await;
            write_http_response(&mut socket, "500 Internal Server Error", b"boom").await;
        });

        let url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut connection = Connection::new(&url)?;

        let bytes = [1u8, 2, 3];
        let params = [
            ValueRef::Null,
            ValueRef::Bool(true),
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
            ValueRef::F32(1.5),
            ValueRef::F64(2.5),
            ValueRef::Str("hello"),
            ValueRef::Bytes(&bytes),
            ValueRef::Decimal(Decimal::new(123, 2)),
            ValueRef::Date(Date::constant(2024, 1, 2)),
            ValueRef::Time(Time::constant(10, 20, 30, 0)),
            ValueRef::DateTime(DateTime::constant(2024, 1, 2, 10, 20, 30, 0)),
            ValueRef::Uuid(Uuid::nil()),
        ];
        let sql = "INSERT INTO t VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)";
        let affected = connection.execute_refs(sql, &params).await?;
        assert_eq!(affected, 0);

        let err = connection.execute("SELECT 1", ()).await;
        assert!(err.is_err());

        server.await.map_err(Error::io_from)?;
        Ok(())
    }

    #[tokio::test]
    async fn test_query_refs_with_params_and_error() -> Result<()> {
        let mut payload = Vec::new();
        write_header(&mut payload, &[("k", "Int32"), ("v", "String")]);
        payload.extend_from_slice(&[42, 0, 0, 0]);
        write_str(&mut payload, "ok");

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept 1");
            let _req = read_http_request(&mut socket).await;
            write_http_response(&mut socket, "200 OK", &payload).await;

            let (mut socket, _) = listener.accept().await.expect("accept 2");
            let _req = read_http_request(&mut socket).await;
            write_http_response(&mut socket, "500 Internal Server Error", b"query failed").await;
        });

        let url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut connection = Connection::new(&url)?;

        let params = [ValueRef::I32(42), ValueRef::Str("ok")];
        let mut result = connection.query_refs("SELECT ?, ?", &params).await?;
        let row = result.next().await?.expect("expected row");
        assert_eq!(row.get::<i32>(0)?, 42);
        assert_eq!(row.get::<&str>(1)?, "ok");
        assert!(result.next().await?.is_none());
        drop(result);

        let err = connection.query("SELECT 1", ()).await;
        assert!(err.is_err());

        server.await.map_err(Error::io_from)?;
        Ok(())
    }

    #[test]
    fn test_dollar_in_identifier_does_not_swallow_placeholder() {
        let sql = "SELECT a$b$c FROM t WHERE id = ?";
        assert_eq!(escape_clickhouse_query_literals(sql), sql);
        let with_dollar_quote = "SELECT $tag$literal ? here$tag$ WHERE id = ?";
        assert_eq!(
            escape_clickhouse_query_literals(with_dollar_quote),
            "SELECT $tag$literal ?? here$tag$ WHERE id = ?"
        );
    }

    #[tokio::test]
    async fn test_max_execution_time_setting_only_sent_when_timeout_explicit() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server = tokio::spawn(async move {
            let mut captured = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.expect("accept");
                let req = read_http_request(&mut socket).await;
                captured.push(req);
                write_http_response(&mut socket, "200 OK", &[]).await;
            }
            captured
        });

        // Without ?timeout=, client enforces DEFAULT_REQUEST_TIMEOUT locally and omits
        // max_execution_time so readonly=1 ClickHouse users do not fail with Code 164 (READONLY).
        let default_url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut default_conn = Connection::new(&default_url)?;
        assert_eq!(default_conn.timeout, DEFAULT_REQUEST_TIMEOUT);
        default_conn.execute_refs("SELECT 1", &[]).await?;

        // With explicit ?timeout=30, max_execution_time=30 is sent on the HTTP request.
        let explicit_url = format!(
            "clickhouse://127.0.0.1:{}?scheme=http&timeout=30",
            addr.port()
        );
        let mut explicit_conn = Connection::new(&explicit_url)?;
        assert_eq!(explicit_conn.timeout, Duration::from_secs(30));
        explicit_conn.execute_refs("SELECT 1", &[]).await?;

        let captured = server.await.map_err(|error| Error::io(error.to_string()))?;
        assert!(
            !captured[0].contains("max_execution_time"),
            "default URL must not send max_execution_time setting: {}",
            captured[0]
        );
        assert!(
            captured[1].contains("max_execution_time=30"),
            "explicit timeout URL must send max_execution_time=30: {}",
            captured[1]
        );

        assert!(Connection::new("clickhouse://localhost:8123?scheme=http&timeout=0").is_err());
        assert!(Connection::new("clickhouse://localhost:8123?scheme=http&timeout=abc").is_err());
        Ok(())
    }
}
