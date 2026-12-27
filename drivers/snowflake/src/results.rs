use crate::SnowflakeError;
use jiff::civil::{Date, DateTime, Time};
use rsql_driver::{
    DataType, Error, QueryResult, Result, ResultSchema, Row, TypedQueryResult, ValueRef,
};
use std::collections::VecDeque;
use std::fmt::Display;
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::task::{Context, Poll};

/// Pre-parsed Snowflake column type avoiding per-cell string lowercasing and comparisons.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ColumnKind {
    FixedInt,
    FixedFloat,
    Boolean,
    Date,
    Time,
    Timestamp,
    Text,
}

impl ColumnKind {
    fn from_snowflake_type(snowflake_type: &str, scale: Option<u64>) -> Self {
        if snowflake_type.eq_ignore_ascii_case("fixed") {
            if scale.unwrap_or(0) > 0 {
                Self::FixedFloat
            } else {
                Self::FixedInt
            }
        } else if snowflake_type.eq_ignore_ascii_case("boolean") {
            Self::Boolean
        } else if snowflake_type.eq_ignore_ascii_case("date") {
            Self::Date
        } else if snowflake_type.eq_ignore_ascii_case("time") {
            Self::Time
        } else if snowflake_type.eq_ignore_ascii_case("timestamp_ntz")
            || snowflake_type.eq_ignore_ascii_case("timestamp_ltz")
            || snowflake_type.eq_ignore_ascii_case("timestamp_tz")
        {
            Self::Timestamp
        } else {
            Self::Text
        }
    }

    pub(crate) const fn data_type(self) -> DataType {
        match self {
            Self::FixedInt => DataType::I64,
            Self::FixedFloat => DataType::F64,
            Self::Boolean => DataType::Bool,
            Self::Date => DataType::Date,
            Self::Time => DataType::Time,
            Self::Timestamp => DataType::DateTime,
            Self::Text => DataType::Str,
        }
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
            ColumnKind::FixedFloat => {
                let parsed: f64 = value
                    .parse()
                    .map_err(|error| Self::translate_error(value, error))
                    .map_err(|error| Error::io(error.to_string()))?;
                Ok(ValueRef::F64(parsed))
            }
            ColumnKind::FixedInt => {
                let parsed: i64 = value
                    .parse()
                    .map_err(|error| Self::translate_error(value, error))
                    .map_err(|error| Error::io(error.to_string()))?;
                Ok(ValueRef::I64(parsed))
            }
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
            ColumnKind::Text => Ok(ValueRef::Str(value)),
        }
    }

    #[cfg(test)]
    pub(crate) fn convert_to_value(&self, value: &serde_json::Value) -> Result<rsql_driver::Value> {
        self.convert_to_value_ref(value).map(ValueRef::into_owned)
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

/// Active Snowflake row supporting zero-copy string borrowing from JSON row values.
#[derive(Debug)]
pub struct SnowflakeRow {
    schema: Arc<ResultSchema>,
    column_definitions: Arc<[ColumnDefinition]>,
    values: Vec<serde_json::Value>,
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
        let Some(value) = self.values.get(index) else {
            return Ok(ValueRef::Null);
        };
        column_def.convert_to_value_ref(value)
    }
}

#[derive(Debug)]
pub(crate) struct PartitionFetcher {
    client: reqwest::Client,
    base_url: String,
    handle: String,
    next_partition: usize,
    total_partitions: usize,
}

impl PartitionFetcher {
    pub(crate) const fn new(
        client: reqwest::Client,
        base_url: String,
        handle: String,
        total_partitions: usize,
    ) -> Self {
        Self {
            client,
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
        let url = format!("{}/{}", self.base_url, self.handle);
        Some(Box::pin(async move {
            let response = client
                .get(&url)
                .query(&[("partition", partition.to_string())])
                .send()
                .await
                .map_err(SnowflakeError::Request)
                .map_err(|error| Error::io(error.to_string()))?
                .error_for_status()
                .map_err(SnowflakeError::Response)
                .map_err(|error| Error::io(error.to_string()))?;
            let mut response_json: serde_json::Value = response
                .json()
                .await
                .map_err(|error| {
                    SnowflakeError::ResponseContent(format!(
                        "Error parsing partition response: {error}"
                    ))
                })
                .map_err(|error| Error::io(error.to_string()))?;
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
    done: bool,
}

impl std::fmt::Debug for SnowflakeQueryResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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
                });
                return Poll::Ready(Ok(true));
            }

            if this.in_flight.is_none() {
                let next_fut = this
                    .fetcher
                    .as_mut()
                    .and_then(PartitionFetcher::next_future);
                if let Some(fut) = next_fut {
                    this.in_flight = Some(fut);
                } else {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Ok(false));
                }
            }

            let Some(fut) = this.in_flight.as_mut() else {
                this.current = None;
                this.done = true;
                return Poll::Ready(Ok(false));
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
            ("fixed", Some(2), ColumnKind::FixedFloat, DataType::F64),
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
                ColumnKind::Timestamp,
                DataType::DateTime,
            ),
            ("text", None, ColumnKind::Text, DataType::Str),
            ("real", None, ColumnKind::Text, DataType::Str),
            ("binary", None, ColumnKind::Text, DataType::Str),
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

        // Text / variant / binary / real / object / array pass through as strings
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
        assert_eq!(parsed.data_type(), DataType::F64);

        assert!(ColumnDefinition::try_from_value(&json!({"type": "text"})).is_err());
        assert!(ColumnDefinition::try_from_value(&json!({"name": "a"})).is_err());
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

    #[tokio::test]
    async fn test_snowflake_query_result_streaming_and_errors() -> Result<()> {
        let mock = MockServer::start().await;
        let client = reqwest::Client::new();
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
        let fetcher =
            PartitionFetcher::new(client.clone(), base_url.clone(), "h_ok".to_string(), 3);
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
                "http://127.0.0.1:1/api/v2/statements".to_string(),
                "h_net".to_string(),
                2,
            )),
        );
        assert!(res_net.next().await.is_err());
        Ok(())
    }
}
