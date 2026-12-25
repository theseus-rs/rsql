use aws_sdk_dynamodb::Client;
use aws_sdk_dynamodb::types::AttributeValue;
use indexmap::IndexMap;
use rsql_driver::Error::{Decode, IoError, UnsupportedColumnType};
use rsql_driver::{ArrayRef, MapRef, QueryResult, Result, ResultSchema, Row, Value, ValueRef};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

type DynamoItem = HashMap<String, AttributeValue>;
type PageFuture = Pin<Box<dyn Future<Output = Result<(Vec<DynamoItem>, Option<String>)>> + Send>>;

/// Active `DynamoDB` item row supporting zero-copy `ValueRef<'_>` decoding.
#[derive(Debug)]
struct DynamoDbRow {
    schema: Arc<ResultSchema>,
    item: DynamoItem,
}

impl Row for DynamoDbRow {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn len(&self) -> usize {
        self.schema.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let column = self
            .schema
            .column(index)
            .ok_or_else(|| Decode(format!("column index {index} out of bounds")))?;
        match self.item.get(column.name()) {
            Some(attribute) => convert_to_value_ref(column.name(), attribute),
            None => Ok(ValueRef::Null),
        }
    }
}

/// Streaming `DynamoDB` query result that fetches subsequent pages lazily via `next_token`.
pub struct DynamoDbQueryResult {
    schema: Arc<ResultSchema>,
    client: Client,
    sql: String,
    params: Vec<AttributeValue>,
    pending_items: VecDeque<DynamoItem>,
    next_token: Option<String>,
    in_flight: Option<PageFuture>,
    current: Option<DynamoDbRow>,
    done: bool,
}

impl std::fmt::Debug for DynamoDbQueryResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DynamoDbQueryResult")
            .field("schema", &self.schema)
            .field("pending_items", &self.pending_items.len())
            .field("has_next_token", &self.next_token.is_some())
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl DynamoDbQueryResult {
    pub(crate) fn new(
        schema: Arc<ResultSchema>,
        client: Client,
        sql: String,
        params: Vec<AttributeValue>,
        initial_items: Vec<DynamoItem>,
        next_token: Option<String>,
    ) -> Self {
        Self {
            schema,
            client,
            sql,
            params,
            pending_items: VecDeque::from(initial_items),
            next_token,
            in_flight: None,
            current: None,
            done: false,
        }
    }
}

impl QueryResult for DynamoDbQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(Ok(false));
        }

        loop {
            if let Some(item) = this.pending_items.pop_front() {
                this.current = Some(DynamoDbRow {
                    schema: Arc::clone(&this.schema),
                    item,
                });
                return Poll::Ready(Ok(true));
            }

            if this.in_flight.is_none() {
                let Some(token) = this.next_token.take() else {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Ok(false));
                };
                let client = this.client.clone();
                let sql = this.sql.clone();
                let params = this.params.clone();
                this.in_flight = Some(Box::pin(async move {
                    let mut builder = client.execute_statement().statement(sql).next_token(token);
                    if !params.is_empty() {
                        builder = builder.set_parameters(Some(params));
                    }
                    let result = builder
                        .send()
                        .await
                        .map_err(|error| IoError(format!("{error:?}")))?;
                    Ok((result.items.unwrap_or_default(), result.next_token))
                }));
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
                    this.next_token = None;
                    this.done = true;
                    return Poll::Ready(Err(error));
                }
                Poll::Ready(Ok((items, next_token))) => {
                    this.in_flight = None;
                    this.next_token = next_token;
                    this.pending_items = VecDeque::from(items);
                }
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.current.as_ref().map(|row| row as &dyn Row)
    }
}

fn convert_to_value_ref<'a>(
    column_name: &str,
    attribute: &'a AttributeValue,
) -> Result<ValueRef<'a>> {
    match attribute {
        AttributeValue::B(value) => Ok(ValueRef::Bytes(value.as_ref())),
        AttributeValue::Bool(value) => Ok(ValueRef::Bool(*value)),
        AttributeValue::Null(_) => Ok(ValueRef::Null),
        AttributeValue::S(value) => Ok(ValueRef::Str(value.as_str())),
        AttributeValue::N(value) => parse_number_ref(value),
        AttributeValue::Bs(values) => {
            let mut items = Vec::with_capacity(values.len());
            for value in values {
                items.push(Value::Bytes(value.as_ref().to_vec()));
            }
            Ok(ValueRef::Array(ArrayRef::Owned(items.into_boxed_slice())))
        }
        AttributeValue::L(values) => {
            let mut items = Vec::with_capacity(values.len());
            for item in values {
                items.push(convert_to_value(column_name, item)?);
            }
            Ok(ValueRef::Array(ArrayRef::Owned(items.into_boxed_slice())))
        }
        AttributeValue::M(values) => {
            let mut items = IndexMap::with_capacity(values.len());
            #[expect(
                clippy::iter_over_hash_type,
                reason = "AWS SDK DynamoDB map attributes are returned as HashMap"
            )]
            for (key, value) in values {
                items.insert(
                    Value::String(key.clone()),
                    convert_to_value(column_name, value)?,
                );
            }
            Ok(ValueRef::Map(MapRef::Owned(Box::new(items))))
        }
        AttributeValue::Ns(values) => {
            let mut items = Vec::with_capacity(values.len());
            for value in values {
                items.push(parse_number_ref(value)?.into_owned());
            }
            Ok(ValueRef::Array(ArrayRef::Owned(items.into_boxed_slice())))
        }
        AttributeValue::Ss(values) => {
            let mut items = Vec::with_capacity(values.len());
            for value in values {
                items.push(Value::String(value.clone()));
            }
            Ok(ValueRef::Array(ArrayRef::Owned(items.into_boxed_slice())))
        }
        _ => Err(UnsupportedColumnType {
            column_name: column_name.to_string(),
            column_type: format!("{attribute:?}"),
        }),
    }
}

fn convert_to_value(column_name: &str, attribute: &AttributeValue) -> Result<Value> {
    convert_to_value_ref(column_name, attribute).map(ValueRef::into_owned)
}

fn parse_number_ref<'a>(value: &str) -> Result<ValueRef<'a>> {
    if value.contains('.') {
        let parsed: f64 = value
            .parse()
            .map_err(|error| IoError(format!("{error:?}")))?;
        Ok(ValueRef::F64(parsed))
    } else {
        let parsed: i128 = value
            .parse()
            .map_err(|error| IoError(format!("{error:?}")))?;
        Ok(ValueRef::I128(parsed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aws_sdk_dynamodb::primitives::Blob;
    use rsql_driver::RowExt;

    #[test]
    fn test_string_collections() -> Result<()> {
        let map = AttributeValue::M(HashMap::from([(
            "key".to_string(),
            AttributeValue::S("value".to_string()),
        )]));
        let strings = AttributeValue::Ss(vec!["one".to_string(), "two".to_string()]);

        assert!(matches!(convert_to_value("map", &map)?, Value::Map(_)));
        assert_eq!(
            convert_to_value("strings", &strings)?,
            Value::Array(vec![
                Value::String("one".to_string()),
                Value::String("two".to_string())
            ])
        );
        Ok(())
    }

    #[test]
    fn test_zero_copy_row_decoding() -> Result<()> {
        let schema = ResultSchema::from_names(["id", "name", "payload", "missing"]);
        let item = HashMap::from([
            ("id".to_string(), AttributeValue::N("42".to_string())),
            ("name".to_string(), AttributeValue::S("Alice".to_string())),
            (
                "payload".to_string(),
                AttributeValue::B(Blob::new(vec![0xde, 0xad])),
            ),
        ]);
        let row = DynamoDbRow { schema, item };

        assert_eq!(row.get::<i128>(0)?, 42);
        assert_eq!(row.get::<&str>(1)?, "Alice");
        assert_eq!(row.get::<&[u8]>(2)?, &[0xde, 0xad]);
        assert_eq!(row.get_ref(3)?, ValueRef::Null);
        assert_eq!(row.len(), 4);
        assert_eq!(row.schema().len(), 4);
        assert!(row.get_ref(99).is_err());
        Ok(())
    }

    #[test]
    fn test_all_attribute_value_conversions_and_errors() -> Result<()> {
        assert_eq!(
            convert_to_value_ref("b", &AttributeValue::B(Blob::new(vec![1, 2])))?,
            ValueRef::Bytes(&[1, 2])
        );
        assert_eq!(
            convert_to_value_ref("bool", &AttributeValue::Bool(true))?,
            ValueRef::Bool(true)
        );
        assert_eq!(
            convert_to_value_ref("null", &AttributeValue::Null(true))?,
            ValueRef::Null
        );
        assert_eq!(
            convert_to_value_ref("s", &AttributeValue::S("hi".to_string()))?,
            ValueRef::Str("hi")
        );
        assert_eq!(
            convert_to_value_ref("n_int", &AttributeValue::N("-123456".to_string()))?,
            ValueRef::I128(-123_456)
        );
        assert_eq!(
            convert_to_value_ref("n_float", &AttributeValue::N("3.25".to_string()))?,
            ValueRef::F64(3.25)
        );
        assert!(convert_to_value_ref("n_bad_int", &AttributeValue::N("abc".to_string())).is_err());
        assert!(
            convert_to_value_ref("n_bad_float", &AttributeValue::N("1.2.3".to_string())).is_err()
        );

        let bs = AttributeValue::Bs(vec![Blob::new(vec![1]), Blob::new(vec![2, 3])]);
        assert_eq!(
            convert_to_value("bs", &bs)?,
            Value::Array(vec![Value::Bytes(vec![1]), Value::Bytes(vec![2, 3])])
        );

        let ns = AttributeValue::Ns(vec!["10".to_string(), "2.5".to_string()]);
        assert_eq!(
            convert_to_value("ns", &ns)?,
            Value::Array(vec![Value::I128(10), Value::F64(2.5)])
        );
        assert!(convert_to_value("ns_bad", &AttributeValue::Ns(vec!["x".to_string()])).is_err());
        assert!(
            convert_to_value("ns_bad_float", &AttributeValue::Ns(vec!["x.y".to_string()])).is_err()
        );

        let list = AttributeValue::L(vec![
            AttributeValue::S("a".to_string()),
            AttributeValue::N("7".to_string()),
            AttributeValue::Bool(false),
            AttributeValue::Null(true),
        ]);
        assert_eq!(
            convert_to_value("list", &list)?,
            Value::Array(vec![
                Value::String("a".to_string()),
                Value::I128(7),
                Value::Bool(false),
                Value::Null,
            ])
        );
        assert!(
            convert_to_value(
                "list_bad",
                &AttributeValue::L(vec![AttributeValue::N("bad".to_string())])
            )
            .is_err()
        );

        let bad_map = AttributeValue::M(HashMap::from([(
            "k".to_string(),
            AttributeValue::N("bad".to_string()),
        )]));
        assert!(convert_to_value("map_bad", &bad_map).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_query_result_empty_single_and_multipage_streaming() -> Result<()> {
        use aws_config::BehaviorVersion;
        use aws_credential_types::Credentials;
        use aws_sdk_dynamodb::config::Region;
        use rsql_driver::QueryResultExt;
        use wiremock::matchers::{body_string_contains, header, method};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ExecuteStatement"))
            .and(body_string_contains("tok1"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"Items":[],"NextToken":"tok2"}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ExecuteStatement"))
            .and(body_string_contains("tok2"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"Items":[{"id":{"N":"2"}}]}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ExecuteStatement"))
            .and(body_string_contains("tok_err"))
            .respond_with(ResponseTemplate::new(400).set_body_raw(
                r#"{"__type":"ValidationException","message":"bad token"}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;

        let sdk_config = aws_config::defaults(BehaviorVersion::latest())
            .region(Region::new("us-east-1"))
            .endpoint_url(mock.uri())
            .credentials_provider(Credentials::from_keys("ak", "sk", None))
            .load()
            .await;
        let client = Client::new(&sdk_config);

        // Empty result
        let mut empty = DynamoDbQueryResult::new(
            ResultSchema::empty(),
            client.clone(),
            String::new(),
            Vec::new(),
            Vec::new(),
            None,
        );
        assert!(format!("{empty:?}").contains("DynamoDbQueryResult"));
        assert!(empty.schema().is_empty());
        assert!(empty.current_row().is_none());
        assert!(empty.next().await?.is_none());
        // Calling next() again after done stays None
        assert!(empty.next().await?.is_none());

        // Multi-page result with params and intermediate empty page
        let schema = ResultSchema::from_names(["id"]);
        let item1 = HashMap::from([("id".to_string(), AttributeValue::N("1".to_string()))]);
        let mut paged = DynamoDbQueryResult::new(
            Arc::clone(&schema),
            client.clone(),
            "SELECT id FROM t WHERE k = ?".to_string(),
            vec![AttributeValue::S("v".to_string())],
            vec![item1],
            Some("tok1".to_string()),
        );
        let r1 = paged
            .next()
            .await?
            .ok_or_else(|| Decode("row 1".to_string()))?;
        assert_eq!(r1.get::<i128>(0)?, 1);
        let r2 = paged
            .next()
            .await?
            .ok_or_else(|| Decode("row 2".to_string()))?;
        assert_eq!(r2.get::<i128>(0)?, 2);
        assert!(paged.next().await?.is_none());

        // Error on lazy page fetch
        let mut err_res = DynamoDbQueryResult::new(
            schema,
            client,
            "SELECT id FROM t".to_string(),
            Vec::new(),
            Vec::new(),
            Some("tok_err".to_string()),
        );
        assert!(err_res.next().await.is_err());
        assert!(err_res.next().await?.is_none());
        Ok(())
    }
}
