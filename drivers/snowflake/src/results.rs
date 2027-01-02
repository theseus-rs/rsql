use crate::SnowflakeError;
use crate::driver::KeyPairAuth;
use jiff::Timestamp;
use jiff::civil::{Date, DateTime, Time};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, HeaderName, HeaderValue};
use rsql_driver::{
    DataType, Error, QueryResult, Result, ResultSchema, Row, TypedQueryResult, Value, ValueRef,
};
use rust_decimal::Decimal;
use std::collections::VecDeque;
use std::fmt::{self, Display};
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

const PATH_SEGMENT_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

pub(crate) fn encode_path_segment(segment: &str) -> String {
    utf8_percent_encode(segment, PATH_SEGMENT_ENCODE_SET).to_string()
}

pub(crate) enum SnowflakeAuth {
    OAuth(String),
    KeyPair(Arc<KeyPairAuth>),
}

impl fmt::Debug for SnowflakeAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OAuth(_) => f.write_str("OAuth(***)"),
            Self::KeyPair(_) => f.write_str("KeyPair(***)"),
        }
    }
}

impl SnowflakeAuth {
    pub(crate) fn apply_headers(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder> {
        let (token, token_type) = match self {
            Self::OAuth(tok) => (tok.clone(), "OAUTH"),
            Self::KeyPair(kp) => (kp.current_token()?, "KEYPAIR_JWT"),
        };
        #[expect(
            clippy::map_err_ignore,
            reason = "SnowflakeError maps header conversion failures to a unit variant"
        )]
        let mut auth_value = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| SnowflakeError::MalformedHeaders)
            .map_err(|error| Error::io(error.to_string()))?;
        auth_value.set_sensitive(true);
        Ok(builder.header(AUTHORIZATION, auth_value).header(
            HeaderName::from_static("x-snowflake-authorization-token-type"),
            HeaderValue::from_static(token_type),
        ))
    }
}

pub(crate) const MAX_RESPONSE_BODY_BYTES: usize = 128 * 1024 * 1024;
pub(crate) const MAX_ERROR_BODY_BYTES: usize = 256 * 1024;

pub(crate) async fn read_bounded_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    if let Some(len) = response.content_length()
        && usize::try_from(len).is_ok_and(|n| n > max_bytes)
    {
        return Err(Error::io(format!(
            "Snowflake HTTP response exceeds maximum allowed size of {max_bytes} bytes"
        )));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| SnowflakeError::Request(error.without_url()))
        .map_err(|error| Error::io(error.to_string()))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(Error::io(format!(
                "Snowflake HTTP response exceeds maximum allowed size of {max_bytes} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

pub(crate) async fn read_bounded_json(
    response: reqwest::Response,
    context: &str,
) -> Result<serde_json::Value> {
    let bytes = read_bounded_bytes(response, MAX_RESPONSE_BODY_BYTES).await?;
    serde_json::from_slice(&bytes)
        .map_err(|error| {
            SnowflakeError::ResponseContent(format!("Error parsing {context}: {error}"))
        })
        .map_err(|error| Error::io(error.to_string()))
}

async fn read_bounded_error_text(mut response: reqwest::Response) -> String {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        if let Some(slice) = chunk.get(..take) {
            buf.extend_from_slice(slice);
        }
        if buf.len() >= MAX_ERROR_BODY_BYTES {
            break;
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

pub(crate) async fn parse_http_error(status: StatusCode, response: reqwest::Response) -> Error {
    let body = read_bounded_error_text(response).await;
    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&body) {
        let message = json
            .get("message")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("Snowflake request failed");
        let code = json.get("code").and_then(serde_json::Value::as_str);
        let sql_state = json.get("sqlState").and_then(serde_json::Value::as_str);
        let formatted = match code {
            Some(c) => format!("Snowflake HTTP {status} ({c}): {message}"),
            None => format!("Snowflake HTTP {status}: {message}"),
        };
        if status == StatusCode::UNPROCESSABLE_ENTITY {
            return Error::query_with_state(formatted, sql_state.map(str::to_string), false);
        }
        return Error::io(formatted);
    }
    if body.is_empty() {
        Error::io(format!("Snowflake HTTP {status}"))
    } else {
        Error::io(format!("Snowflake HTTP {status}: {body}"))
    }
}

/// Pre-parsed Snowflake column type avoiding per-cell string lowercasing and comparisons.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ColumnKind {
    FixedInt,
    FixedDecimal,
    Real,
    Binary,
    Boolean,
    Date,
    Time,
    Timestamp,
    TimestampTz,
    Text,
}

impl ColumnKind {
    fn from_snowflake_type(snowflake_type: &str, scale: Option<u64>) -> Self {
        if snowflake_type.eq_ignore_ascii_case("fixed") {
            if scale.unwrap_or(0) > 0 {
                Self::FixedDecimal
            } else {
                Self::FixedInt
            }
        } else if snowflake_type.eq_ignore_ascii_case("real") {
            Self::Real
        } else if snowflake_type.eq_ignore_ascii_case("binary") {
            Self::Binary
        } else if snowflake_type.eq_ignore_ascii_case("boolean") {
            Self::Boolean
        } else if snowflake_type.eq_ignore_ascii_case("date") {
            Self::Date
        } else if snowflake_type.eq_ignore_ascii_case("time") {
            Self::Time
        } else if snowflake_type.eq_ignore_ascii_case("timestamp_ntz")
            || snowflake_type.eq_ignore_ascii_case("timestamp_ltz")
        {
            Self::Timestamp
        } else if snowflake_type.eq_ignore_ascii_case("timestamp_tz") {
            Self::TimestampTz
        } else {
            Self::Text
        }
    }

    pub(crate) const fn data_type(self) -> DataType {
        match self {
            Self::FixedInt => DataType::I64,
            Self::FixedDecimal => DataType::Decimal,
            Self::Real => DataType::F64,
            Self::Binary => DataType::Bytes,
            Self::Boolean => DataType::Bool,
            Self::Date => DataType::Date,
            Self::Time => DataType::Time,
            Self::Timestamp | Self::TimestampTz => DataType::DateTime,
            Self::Text => DataType::Str,
        }
    }

    pub(crate) const fn needs_owned_cache(self) -> bool {
        matches!(self, Self::Binary)
    }
}

#[derive(Debug)]
pub(crate) struct ColumnDefinition {
    name: String,
    native_type: String,
    kind: ColumnKind,
}

impl ColumnDefinition {
    pub(crate) fn new(name: String, snowflake_type: String, scale: Option<u64>) -> Self {
        let kind = ColumnKind::from_snowflake_type(&snowflake_type, scale);
        Self {
            name,
            native_type: snowflake_type,
            kind,
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn native_type(&self) -> &str {
        &self.native_type
    }

    pub(crate) const fn data_type(&self) -> DataType {
        self.kind.data_type()
    }

    fn translate_error(value: &str, error: impl Display) -> SnowflakeError {
        SnowflakeError::ResponseContent(format!("could not parse {value}: {error}"))
    }

    pub(crate) fn convert_to_value_ref<'a>(
        &self,
        value: &'a serde_json::Value,
    ) -> Result<ValueRef<'a>> {
        if matches!(value, serde_json::Value::Null) {
            return Ok(ValueRef::Null);
        }
        let value = value
            .as_str()
            .ok_or_else(|| {
                SnowflakeError::ResponseContent(format!(
                    "row data contained non-string value before parsing {value}"
                ))
            })
            .map_err(|error| Error::io(error.to_string()))?;

        match self.kind {
            ColumnKind::FixedDecimal => {
                if let Ok(decimal) =
                    Decimal::from_str_exact(value).or_else(|_| Decimal::from_scientific(value))
                {
                    return Ok(ValueRef::Decimal(decimal));
                }
                // Validate numeric syntax before falling back to Str for >28-digit DECIMALs
                if is_valid_decimal_literal(value) {
                    Ok(ValueRef::Str(value))
                } else {
                    Err(Error::io(
                        Self::translate_error(value, "invalid decimal").to_string(),
                    ))
                }
            }
            ColumnKind::FixedInt => {
                if let Ok(parsed) = value.parse::<i64>() {
                    return Ok(ValueRef::I64(parsed));
                }
                if let Ok(parsed) = value.parse::<i128>() {
                    return Ok(ValueRef::I128(parsed));
                }
                if is_valid_integer_literal(value) {
                    return Ok(ValueRef::Str(value));
                }
                Err(Error::io(
                    Self::translate_error(value, "invalid integer").to_string(),
                ))
            }
            ColumnKind::Real => {
                let parsed = match value {
                    "NaN" | "nan" => f64::NAN,
                    "inf" | "Inf" | "Infinity" => f64::INFINITY,
                    "-inf" | "-Inf" | "-Infinity" => f64::NEG_INFINITY,
                    _ => value
                        .parse::<f64>()
                        .map_err(|error| Self::translate_error(value, error))
                        .map_err(|error| Error::io(error.to_string()))?,
                };
                Ok(ValueRef::F64(parsed))
            }
            ColumnKind::Binary => Err(Error::decode(
                "Snowflake binary cell must be decoded via owned cache",
            )),
            ColumnKind::Boolean => {
                let parsed: bool = value
                    .parse()
                    .map_err(|error| Self::translate_error(value, error))
                    .map_err(|error| Error::io(error.to_string()))?;
                Ok(ValueRef::Bool(parsed))
            }
            ColumnKind::Date => Ok(ValueRef::Date(Date::from_str(value)?)),
            ColumnKind::Time => Ok(ValueRef::Time(Time::from_str(value)?)),
            ColumnKind::Timestamp => Ok(ValueRef::DateTime(DateTime::from_str(value)?)),
            ColumnKind::TimestampTz => Ok(ValueRef::Timestamp(Timestamp::from_str(value)?)),
            ColumnKind::Text => Ok(ValueRef::Str(value)),
        }
    }

    pub(crate) fn convert_to_owned(&self, value: &serde_json::Value) -> Result<Value> {
        if matches!(value, serde_json::Value::Null) {
            return Ok(Value::Null);
        }
        if self.kind == ColumnKind::Binary {
            let hex = value
                .as_str()
                .ok_or_else(|| {
                    SnowflakeError::ResponseContent(format!(
                        "row data contained non-string value before parsing {value}"
                    ))
                })
                .map_err(|error| Error::io(error.to_string()))?;
            return Ok(Value::Bytes(decode_hex(hex)?));
        }
        self.convert_to_value_ref(value).map(ValueRef::into_owned)
    }

    #[cfg(test)]
    pub(crate) fn convert_to_value(&self, value: &serde_json::Value) -> Result<Value> {
        self.convert_to_owned(value)
    }

    pub(crate) fn try_from_value(value: &serde_json::Value) -> Result<Self> {
        let name = value
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                SnowflakeError::ResponseContent("missing column name in response".into())
            })
            .map_err(|error| Error::io(error.to_string()))?
            .to_string();
        let snowflake_type = value
            .get("type")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                SnowflakeError::ResponseContent("missing column type in response".into())
            })
            .map_err(|error| Error::io(error.to_string()))?
            .to_string();
        let scale = value.get("scale").and_then(serde_json::Value::as_u64);

        Ok(Self::new(name, snowflake_type, scale))
    }
}

/// Active Snowflake row supporting zero-copy string borrowing from JSON row values and lazy
/// owned caching for `BINARY` hex cells.
#[derive(Debug)]
pub struct SnowflakeRow {
    schema: Arc<ResultSchema>,
    column_definitions: Arc<[ColumnDefinition]>,
    values: Vec<serde_json::Value>,
    extras: OnceLock<Vec<OnceLock<Option<Value>>>>,
}

impl Row for SnowflakeRow {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn len(&self) -> usize {
        self.column_definitions.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let column_def = self
            .column_definitions
            .get(index)
            .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))?;
        if let Some(slots) = self.extras.get()
            && let Some(slot) = slots.get(index)
            && let Some(cached) = slot.get()
        {
            return Ok(cached.as_ref().map_or(ValueRef::Null, Value::as_ref));
        }
        let Some(value) = self.values.get(index) else {
            return Ok(ValueRef::Null);
        };
        if value.is_null() {
            return Ok(ValueRef::Null);
        }
        if column_def.kind.needs_owned_cache() {
            let owned = column_def.convert_to_owned(value)?;
            let slots = self.extras.get_or_init(|| {
                let mut vec = Vec::with_capacity(self.column_definitions.len());
                vec.resize_with(self.column_definitions.len(), OnceLock::new);
                vec
            });
            let slot = slots
                .get(index)
                .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))?;
            let stored = slot.get_or_init(|| Some(owned));
            return Ok(stored.as_ref().map_or(ValueRef::Null, Value::as_ref));
        }
        column_def.convert_to_value_ref(value)
    }
}

fn is_valid_integer_literal(text: &str) -> bool {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_decimal_literal(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (mantissa, exp) = match unsigned.find(['e', 'E']) {
        Some(idx) => {
            let Some(m) = unsigned.get(..idx) else {
                return false;
            };
            let Some(e) = unsigned.get(idx + 1..) else {
                return false;
            };
            let e_digits = e.strip_prefix(['+', '-']).unwrap_or(e);
            if e_digits.is_empty() || !e_digits.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
            (m, true)
        }
        None => (unsigned, false),
    };
    let _ = exp;
    let (int_part, frac_part) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    (!int_part.is_empty() || !frac_part.is_empty())
        && int_part.bytes().all(|b| b.is_ascii_digit())
        && frac_part.bytes().all(|b| b.is_ascii_digit())
}

fn decode_hex(hex: &str) -> Result<Vec<u8>> {
    let trimmed = hex.trim();
    if !trimmed.len().is_multiple_of(2) {
        return Err(Error::decode(format!(
            "invalid Snowflake hex binary value (odd length): {trimmed}"
        )));
    }
    let bytes = trimmed.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let (pairs, _) = bytes.as_chunks::<2>();
    for &[hi, lo] in pairs {
        let high = hex_nibble(hi)
            .ok_or_else(|| Error::decode(format!("invalid Snowflake hex binary: {trimmed}")))?;
        let low = hex_nibble(lo)
            .ok_or_else(|| Error::decode(format!("invalid Snowflake hex binary: {trimmed}")))?;
        out.push((high << 4) | low);
    }
    Ok(out)
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

pub(crate) struct PartitionFetcher {
    client: reqwest::Client,
    auth: Arc<SnowflakeAuth>,
    base_url: String,
    handle: String,
    next_partition: usize,
    total_partitions: usize,
}

impl fmt::Debug for PartitionFetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PartitionFetcher")
            .field("base_url", &self.base_url)
            .field("handle", &self.handle)
            .field("next_partition", &self.next_partition)
            .field("total_partitions", &self.total_partitions)
            .finish_non_exhaustive()
    }
}

impl PartitionFetcher {
    pub(crate) const fn new(
        client: reqwest::Client,
        auth: Arc<SnowflakeAuth>,
        base_url: String,
        handle: String,
        total_partitions: usize,
    ) -> Self {
        Self {
            client,
            auth,
            base_url,
            handle,
            next_partition: 1,
            total_partitions,
        }
    }

    fn next_future(&mut self) -> Option<PartitionFuture> {
        if self.next_partition >= self.total_partitions {
            return None;
        }
        let partition = self.next_partition;
        self.next_partition += 1;
        let client = self.client.clone();
        let auth = Arc::clone(&self.auth);
        let encoded_handle = encode_path_segment(&self.handle);
        let url = format!("{}/{encoded_handle}", self.base_url);
        Some(Box::pin(async move {
            let request = auth.apply_headers(
                client
                    .get(&url)
                    .query(&[("partition", partition.to_string())]),
            )?;
            let response = request
                .send()
                .await
                .map_err(|error| SnowflakeError::Request(error.without_url()))
                .map_err(|error| Error::io(error.to_string()))?;
            let status = response.status();
            if !status.is_success() {
                return Err(parse_http_error(status, response).await);
            }
            let mut response_json = read_bounded_json(response, "partition response").await?;
            take_data_rows(&mut response_json)
        }))
    }
}

pub(crate) fn take_data_rows(
    result_data: &mut serde_json::Value,
) -> Result<Vec<serde_json::Value>> {
    result_data
        .get_mut("data")
        .and_then(serde_json::Value::as_array_mut)
        .map(std::mem::take)
        .ok_or_else(|| {
            Error::io(
                SnowflakeError::ResponseContent("Snowflake Response missing row data".into())
                    .to_string(),
            )
        })
}

pub(crate) const MAX_PARTITIONS: usize = 100_000;
const MAX_CONSECUTIVE_EMPTY_PARTITIONS: usize = 16;

type PartitionFuture = Pin<Box<dyn Future<Output = Result<Vec<serde_json::Value>>> + Send>>;

/// Streaming Snowflake query result holding only one partition in memory at a time and fetching
/// subsequent partitions lazily on demand.
pub struct SnowflakeQueryResult {
    schema: Arc<ResultSchema>,
    column_definitions: Arc<[ColumnDefinition]>,
    pending_rows: VecDeque<serde_json::Value>,
    current: Option<SnowflakeRow>,
    fetcher: Option<PartitionFetcher>,
    in_flight: Option<PartitionFuture>,
    consecutive_empty_partitions: usize,
    done: bool,
}

impl fmt::Debug for SnowflakeQueryResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SnowflakeQueryResult")
            .field("schema", &self.schema)
            .field("pending_rows", &self.pending_rows.len())
            .field("fetcher", &self.fetcher)
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl SnowflakeQueryResult {
    pub(crate) fn new(
        schema: Arc<ResultSchema>,
        column_definitions: Vec<ColumnDefinition>,
        initial_rows: Vec<serde_json::Value>,
        fetcher: Option<PartitionFetcher>,
    ) -> Self {
        Self {
            schema,
            column_definitions: Arc::from(column_definitions),
            pending_rows: VecDeque::from(initial_rows),
            current: None,
            fetcher,
            in_flight: None,
            consecutive_empty_partitions: 0,
            done: false,
        }
    }
}

impl QueryResult for SnowflakeQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(Ok(false));
        }

        loop {
            if let Some(mut row_json) = this.pending_rows.pop_front() {
                let Some(values) = row_json.as_array_mut().map(std::mem::take) else {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Err(Error::io(
                        SnowflakeError::ResponseContent(
                            "Snowflake row data was not a JSON array".into(),
                        )
                        .to_string(),
                    )));
                };
                this.current = Some(SnowflakeRow {
                    schema: Arc::clone(&this.schema),
                    column_definitions: Arc::clone(&this.column_definitions),
                    values,
                    extras: OnceLock::new(),
                });
                return Poll::Ready(Ok(true));
            }

            let fut = if let Some(fut) = &mut this.in_flight {
                fut
            } else {
                let next_fut = this
                    .fetcher
                    .as_mut()
                    .and_then(PartitionFetcher::next_future);
                if let Some(fut) = next_fut {
                    this.in_flight.insert(fut)
                } else {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Ok(false));
                }
            };

            match fut.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => {
                    this.in_flight = None;
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Err(error));
                }
                Poll::Ready(Ok(rows)) => {
                    this.in_flight = None;
                    if rows.is_empty() {
                        this.consecutive_empty_partitions =
                            this.consecutive_empty_partitions.saturating_add(1);
                        if this.consecutive_empty_partitions > MAX_CONSECUTIVE_EMPTY_PARTITIONS {
                            this.current = None;
                            this.done = true;
                            return Poll::Ready(Err(Error::io(format!(
                                "Snowflake result exceeded maximum consecutive empty partitions ({MAX_CONSECUTIVE_EMPTY_PARTITIONS})"
                            ))));
                        }
                    } else {
                        this.consecutive_empty_partitions = 0;
                    }
                    this.pending_rows = VecDeque::from(rows);
                }
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.current.as_ref().map(|row| row as &dyn Row)
    }
}

impl TypedQueryResult for SnowflakeQueryResult {
    type Row<'r>
        = SnowflakeRow
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&SnowflakeRow> {
        self.current.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{ColumnInfo, QueryResultExt, RowExt};
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn test_column_kind_and_definition_all_snowflake_types() -> Result<()> {
        let cases = [
            ("fixed", None, ColumnKind::FixedInt, DataType::I64),
            ("FIXED", Some(0), ColumnKind::FixedInt, DataType::I64),
            (
                "fixed",
                Some(2),
                ColumnKind::FixedDecimal,
                DataType::Decimal,
            ),
            ("real", None, ColumnKind::Real, DataType::F64),
            ("binary", None, ColumnKind::Binary, DataType::Bytes),
            ("boolean", None, ColumnKind::Boolean, DataType::Bool),
            ("BOOLEAN", None, ColumnKind::Boolean, DataType::Bool),
            ("date", None, ColumnKind::Date, DataType::Date),
            ("time", None, ColumnKind::Time, DataType::Time),
            (
                "timestamp_ntz",
                None,
                ColumnKind::Timestamp,
                DataType::DateTime,
            ),
            (
                "timestamp_ltz",
                None,
                ColumnKind::Timestamp,
                DataType::DateTime,
            ),
            (
                "timestamp_tz",
                None,
                ColumnKind::TimestampTz,
                DataType::DateTime,
            ),
            ("text", None, ColumnKind::Text, DataType::Str),
            ("variant", None, ColumnKind::Text, DataType::Str),
            ("object", None, ColumnKind::Text, DataType::Str),
            ("array", None, ColumnKind::Text, DataType::Str),
        ];

        for (sf_type, scale, expected_kind, expected_dt) in cases {
            let def = ColumnDefinition::new("col".to_string(), sf_type.to_string(), scale);
            assert_eq!(def.name(), "col");
            assert_eq!(def.native_type(), sf_type);
            assert_eq!(def.kind, expected_kind);
            assert_eq!(def.data_type(), expected_dt);
        }

        // Verify real, binary hex, fixed decimal, and >i64::MAX fixed integer decoding
        let real_col = ColumnDefinition::new("r".to_string(), "real".to_string(), None);
        assert_eq!(
            real_col.convert_to_value_ref(&json!("2.5"))?,
            ValueRef::F64(2.5)
        );
        let bin_col = ColumnDefinition::new("b".to_string(), "binary".to_string(), None);
        assert_eq!(
            bin_col.convert_to_value(&json!("deadBEEF"))?,
            Value::Bytes(vec![0xde, 0xad, 0xbe, 0xef])
        );
        let big_int_col = ColumnDefinition::new("n".to_string(), "fixed".to_string(), Some(0));
        assert_eq!(
            big_int_col.convert_to_value_ref(&json!("99999999999999999999999999999"))?,
            ValueRef::I128(99_999_999_999_999_999_999_999_999_999)
        );

        // Text / variant / object / array pass through as strings
        let text_col = ColumnDefinition::new("payload".to_string(), "variant".to_string(), None);
        assert_eq!(
            text_col.convert_to_value_ref(&json!("{\"k\":1}"))?,
            ValueRef::Str("{\"k\":1}")
        );
        // Non-string JSON value fails
        assert!(text_col.convert_to_value_ref(&json!(42)).is_err());

        // try_from_value valid & missing fields
        let parsed = ColumnDefinition::try_from_value(&json!({
            "name": "amount",
            "type": "fixed",
            "scale": 3
        }))?;
        assert_eq!(parsed.name(), "amount");
        assert_eq!(parsed.data_type(), DataType::Decimal);

        assert!(ColumnDefinition::try_from_value(&json!({"type": "text"})).is_err());
        assert!(ColumnDefinition::try_from_value(&json!({"name": "a"})).is_err());
        Ok(())
    }

    #[test]
    fn test_timestamp_tz_decoding_preserves_utc_instant() -> Result<()> {
        let col = ColumnDefinition::new("ts_tz".to_string(), "timestamp_tz".to_string(), None);
        assert_eq!(col.data_type(), DataType::DateTime);

        let cases = [
            ("2025-03-15T09:08:07.123-0700", "2025-03-15T16:08:07.123Z"),
            ("2025-03-15T09:08:07.123+05:30", "2025-03-15T03:38:07.123Z"),
            ("2025-03-15T09:08:07.123+0000", "2025-03-15T09:08:07.123Z"),
            ("2025-03-15T09:08:07.123-0000", "2025-03-15T09:08:07.123Z"),
            ("2025-03-15T09:08:07.123Z", "2025-03-15T09:08:07.123Z"),
        ];
        for (input, expected_utc) in cases {
            let expected = Timestamp::from_str(expected_utc)?;
            assert_eq!(
                col.convert_to_value_ref(&json!(input))?,
                ValueRef::Timestamp(expected),
                "input: {input}"
            );
        }

        // Naive datetime without offset must fail for TIMESTAMP_TZ
        assert!(
            col.convert_to_value_ref(&json!("2025-03-15T09:08:07.123"))
                .is_err()
        );
        assert!(col.convert_to_value_ref(&json!("not_a_timestamp")).is_err());
        Ok(())
    }

    #[test]
    fn test_snowflake_row_and_take_data_rows() -> Result<()> {
        let defs = Arc::from(vec![
            ColumnDefinition::new("id".to_string(), "fixed".to_string(), Some(0)),
            ColumnDefinition::new("label".to_string(), "text".to_string(), None),
            ColumnDefinition::new("extra".to_string(), "text".to_string(), None),
        ]);
        let schema = ResultSchema::new(vec![
            ColumnInfo::with_type("id", DataType::I64, "fixed", None),
            ColumnInfo::with_type("label", DataType::Str, "text", None),
            ColumnInfo::with_type("extra", DataType::Str, "text", None),
        ]);
        // Short row (only 2 values for 3 columns -> index 2 yields Null)
        let row = SnowflakeRow {
            schema,
            column_definitions: defs,
            values: vec![json!("7"), json!("hello")],
            extras: OnceLock::new(),
        };
        assert_eq!(row.schema().len(), 3);
        assert_eq!(row.len(), 3);
        assert_eq!(row.get::<i64>(0)?, 7);
        assert_eq!(row.get::<&str>(1)?, "hello");
        assert_eq!(row.get_ref(2)?, ValueRef::Null);
        assert!(row.get_ref(99).is_err());

        let mut missing_data = json!({"other": []});
        assert!(take_data_rows(&mut missing_data).is_err());
        let mut non_array_data = json!({"data": "bad"});
        assert!(take_data_rows(&mut non_array_data).is_err());
        Ok(())
    }

    #[expect(
        clippy::too_many_lines,
        reason = "integration mock test covers streaming partitions and error paths"
    )]
    #[tokio::test]
    async fn test_snowflake_query_result_streaming_and_errors() -> Result<()> {
        let mock = MockServer::start().await;
        let client = crate::driver::test_http_client();
        let base_url = format!("{}/api/v2/statements", mock.uri());

        // Partition 1 succeeds with 1 row
        Mock::given(method("GET"))
            .and(path("/api/v2/statements/h_ok"))
            .and(query_param("partition", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [["p1"]]})))
            .mount(&mock)
            .await;
        // Partition 2 succeeds with 1 row
        Mock::given(method("GET"))
            .and(path("/api/v2/statements/h_ok"))
            .and(query_param("partition", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [["p2"]]})))
            .mount(&mock)
            .await;

        let schema = ResultSchema::from_names(["v"]);
        let make_defs = || {
            vec![ColumnDefinition::new(
                "v".to_string(),
                "text".to_string(),
                None,
            )]
        };

        // 3-partition streaming + Debug + current_row before advance + re-poll after done
        let auth = Arc::new(SnowflakeAuth::OAuth("tok".to_string()));
        let fetcher = PartitionFetcher::new(
            client.clone(),
            Arc::clone(&auth),
            base_url.clone(),
            "h_ok".to_string(),
            3,
        );
        let mut res = SnowflakeQueryResult::new(
            Arc::clone(&schema),
            make_defs(),
            vec![json!(["p0"])],
            Some(fetcher),
        );
        assert!(format!("{res:?}").contains("SnowflakeQueryResult"));
        assert_eq!(res.schema().len(), 1);
        assert!(res.current_row().is_none());

        let mut collected = Vec::new();
        while let Some(row) = res.next().await? {
            collected.push(row.get::<&str>(0)?.to_string());
        }
        assert_eq!(collected, vec!["p0", "p1", "p2"]);
        assert!(res.next().await?.is_none());

        // Non-array row item returns error and sets done
        let mut bad_row = SnowflakeQueryResult::new(
            Arc::clone(&schema),
            make_defs(),
            vec![json!("not-an-array")],
            None,
        );
        assert!(bad_row.next().await.is_err());
        assert!(bad_row.next().await?.is_none());

        // Partition HTTP 500 error
        Mock::given(method("GET"))
            .and(path("/api/v2/statements/h_500"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock)
            .await;
        let mut res_500 = SnowflakeQueryResult::new(
            Arc::clone(&schema),
            make_defs(),
            Vec::new(),
            Some(PartitionFetcher::new(
                client.clone(),
                Arc::clone(&auth),
                base_url.clone(),
                "h_500".to_string(),
                2,
            )),
        );
        assert!(res_500.next().await.is_err());

        // Partition invalid JSON response
        Mock::given(method("GET"))
            .and(path("/api/v2/statements/h_badjson"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not-json"))
            .mount(&mock)
            .await;
        let mut res_badjson = SnowflakeQueryResult::new(
            Arc::clone(&schema),
            make_defs(),
            Vec::new(),
            Some(PartitionFetcher::new(
                client.clone(),
                Arc::clone(&auth),
                base_url,
                "h_badjson".to_string(),
                2,
            )),
        );
        assert!(res_badjson.next().await.is_err());

        // Partition network error (unreachable port)
        let mut res_net = SnowflakeQueryResult::new(
            schema,
            make_defs(),
            Vec::new(),
            Some(PartitionFetcher::new(
                client,
                auth,
                "http://127.0.0.1:1/api/v2/statements".to_string(),
                "h_net".to_string(),
                2,
            )),
        );
        assert!(res_net.next().await.is_err());
        Ok(())
    }
}
