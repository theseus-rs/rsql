use crate::config::Auth;
use crate::convert::{ColumnKind, json_to_owned_value, json_to_value_ref};
use reqwest::header::HeaderMap;
use rsql_driver::{
    Error, QueryResult, Result, ResultSchema, Row, TypedQueryResult, Value, ValueRef,
};
use serde::Deserialize;
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

#[derive(Debug, Deserialize)]
pub(crate) struct TrinoColumn {
    pub(crate) name: String,
    #[serde(rename = "type")]
    pub(crate) raw_type: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TrinoError {
    pub(crate) message: String,
    #[serde(rename = "errorName")]
    pub(crate) error_name: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct StatementResponse {
    #[serde(rename = "nextUri")]
    pub(crate) next_uri: Option<String>,
    pub(crate) columns: Option<Vec<TrinoColumn>>,
    pub(crate) data: Option<Vec<Vec<serde_json::Value>>>,
    #[serde(rename = "updateCount")]
    pub(crate) update_count: Option<u64>,
    pub(crate) error: Option<TrinoError>,
}

impl StatementResponse {
    pub(crate) fn check_error(&self) -> Result<()> {
        if let Some(error) = &self.error {
            let message = match &error.error_name {
                Some(name) => format!("{name}: {}", error.message),
                None => error.message.clone(),
            };
            return Err(Error::io(message));
        }
        Ok(())
    }
}

/// Active Trino row supporting zero-copy scalar borrowing and lazy owned caching for complex
/// values (`varbinary`, `array`, `map`, `row`).
#[derive(Debug)]
pub struct TrinoRow {
    schema: Arc<ResultSchema>,
    column_kinds: Arc<[ColumnKind]>,
    values: Vec<serde_json::Value>,
    extras: OnceLock<Vec<OnceLock<Option<Value>>>>,
}

impl TrinoRow {
    const fn new(
        schema: Arc<ResultSchema>,
        column_kinds: Arc<[ColumnKind]>,
        values: Vec<serde_json::Value>,
    ) -> Self {
        Self {
            schema,
            column_kinds,
            values,
            extras: OnceLock::new(),
        }
    }

    fn replace_values(&mut self, values: Vec<serde_json::Value>) {
        self.values = values;
        if let Some(slots) = self.extras.get_mut() {
            for slot in slots {
                drop(slot.take());
            }
        }
    }
}

impl Row for TrinoRow {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn len(&self) -> usize {
        self.column_kinds.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let Some(&kind) = self.column_kinds.get(index) else {
            return Err(Error::decode(format!("column index {index} out of bounds")));
        };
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
        if kind.needs_owned_cache() {
            let owned = json_to_owned_value(kind, value)?;
            let slots = self.extras.get_or_init(|| {
                let mut vec = Vec::with_capacity(self.column_kinds.len());
                vec.resize_with(self.column_kinds.len(), OnceLock::new);
                vec
            });
            let slot = slots
                .get(index)
                .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))?;
            let stored = slot.get_or_init(|| Some(owned));
            return Ok(stored.as_ref().map_or(ValueRef::Null, Value::as_ref));
        }
        json_to_value_ref(kind, value)
    }
}

type PageFuture =
    Pin<Box<dyn Future<Output = Result<(Vec<Vec<serde_json::Value>>, Option<String>)>> + Send>>;

#[derive(Clone, Debug)]
pub(crate) struct PageClient {
    pub(crate) client: reqwest::Client,
    pub(crate) user: String,
    pub(crate) auth: Auth,
}

impl PageClient {
    pub(crate) async fn fetch_page(
        self,
        next_uri: String,
    ) -> Result<(StatementResponse, HeaderMap)> {
        let mut request = self
            .client
            .get(&next_uri)
            .header("X-Trino-User", &self.user);
        if let Some(header) = self.auth.header_value() {
            request = request.header("Authorization", header);
        }
        let response = request.send().await.map_err(Error::io_from)?;
        let status = response.status();
        let headers = response.headers().clone();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(Error::io(format!("Trino HTTP {status}: {body}")));
        }
        let parsed: StatementResponse = response
            .json()
            .await
            .map_err(|error| Error::io(format!("failed to parse Trino response: {error}")))?;
        parsed.check_error()?;
        Ok((parsed, headers))
    }
}

/// Streaming Trino query result fetching subsequent `nextUri` pages lazily on demand.
pub struct TrinoQueryResult {
    schema: Arc<ResultSchema>,
    column_kinds: Arc<[ColumnKind]>,
    page_client: PageClient,
    pending_rows: VecDeque<Vec<serde_json::Value>>,
    next_uri: Option<String>,
    in_flight: Option<PageFuture>,
    current: Option<TrinoRow>,
    done: bool,
}

impl std::fmt::Debug for TrinoQueryResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrinoQueryResult")
            .field("schema", &self.schema)
            .field("pending_rows", &self.pending_rows.len())
            .field("has_next_uri", &self.next_uri.is_some())
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl TrinoQueryResult {
    pub(crate) fn new(
        schema: Arc<ResultSchema>,
        column_kinds: Vec<ColumnKind>,
        page_client: PageClient,
        initial_rows: Vec<Vec<serde_json::Value>>,
        next_uri: Option<String>,
    ) -> Self {
        Self {
            schema,
            column_kinds: Arc::from(column_kinds),
            page_client,
            pending_rows: VecDeque::from(initial_rows),
            next_uri,
            in_flight: None,
            current: None,
            done: false,
        }
    }
}

impl QueryResult for TrinoQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(Ok(false));
        }

        loop {
            if let Some(row_values) = this.pending_rows.pop_front() {
                if let Some(current) = this.current.as_mut() {
                    current.replace_values(row_values);
                } else {
                    this.current = Some(TrinoRow::new(
                        Arc::clone(&this.schema),
                        Arc::clone(&this.column_kinds),
                        row_values,
                    ));
                }
                return Poll::Ready(Ok(true));
            }

            let fut = if let Some(fut) = this.in_flight.as_mut() {
                fut
            } else {
                let Some(next_uri) = this.next_uri.take() else {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Ok(false));
                };
                let page_client = this.page_client.clone();
                this.in_flight.insert(Box::pin(async move {
                    let (resp, _) = page_client.fetch_page(next_uri).await?;
                    Ok((resp.data.unwrap_or_default(), resp.next_uri))
                }))
            };

            match fut.as_mut().poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(error)) => {
                    this.in_flight = None;
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Err(error));
                }
                Poll::Ready(Ok((rows, next_uri))) => {
                    this.in_flight = None;
                    this.next_uri = next_uri;
                    this.pending_rows = VecDeque::from(rows);
                }
            }
        }
    }

    fn current_row(&self) -> Option<&dyn Row> {
        self.current.as_ref().map(|row| row as &dyn Row)
    }
}

impl TypedQueryResult for TrinoQueryResult {
    type Row<'r>
        = TrinoRow
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&TrinoRow> {
        self.current.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{ColumnInfo, DataType, QueryResultExt, RowExt};
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn test_trino_row_scalar_and_cached_complex() -> Result<()> {
        let schema = ResultSchema::new(vec![
            ColumnInfo::with_type("id", DataType::I32, "integer", None),
            ColumnInfo::with_type("tags", DataType::Array, "array(varchar)", None),
            ColumnInfo::with_type("extra", DataType::Str, "varchar", None),
        ]);
        let kinds = Arc::from(vec![
            ColumnKind::Integer,
            ColumnKind::Array,
            ColumnKind::VarChar,
        ]);
        let mut row = TrinoRow::new(schema, kinds, vec![json!(7), json!(["a", "b"])]);
        assert_eq!(row.schema().len(), 3);
        assert_eq!(row.len(), 3);
        assert_eq!(row.get::<i32>(0)?, 7);
        assert_eq!(
            row.get_ref(1)?.into_owned(),
            Value::Array(vec![
                Value::String("a".to_string()),
                Value::String("b".to_string())
            ])
        );
        // Second read hits OnceLock cache
        assert_eq!(
            row.get_ref(1)?.into_owned(),
            Value::Array(vec![
                Value::String("a".to_string()),
                Value::String("b".to_string())
            ])
        );
        // Missing trailing column returns Null
        assert_eq!(row.get_ref(2)?, ValueRef::Null);
        assert!(row.get_ref(99).is_err());

        // Replace row resets cached complex values
        row.replace_values(vec![json!(8), json!(["c"]), json!("ok")]);
        assert_eq!(row.get::<i32>(0)?, 8);
        assert_eq!(
            row.get_ref(1)?.into_owned(),
            Value::Array(vec![Value::String("c".to_string())])
        );
        assert_eq!(row.get::<&str>(2)?, "ok");
        // A shorter cache must fail cleanly instead of indexing past the last slot.
        row.extras.get_mut().expect("populated cache").clear();
        assert!(row.get_ref(1).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_trino_query_result_paging_and_errors() -> Result<()> {
        let mock = MockServer::start().await;
        let uri = mock.uri();

        Mock::given(method("GET"))
            .and(path("/page/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "nextUri": format!("{uri}/page/2"),
                "data": []
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/page/2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "data": [[2], [3]]
            })))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .and(path("/page/err"))
            .respond_with(ResponseTemplate::new(500).set_body_string("server error"))
            .mount(&mock)
            .await;

        let schema = ResultSchema::from_names(["n"]);
        let page_client = PageClient {
            client: reqwest::Client::new(),
            user: "test".to_string(),
            auth: Auth::None,
        };
        let mut res = TrinoQueryResult::new(
            Arc::clone(&schema),
            vec![ColumnKind::Integer],
            page_client.clone(),
            vec![vec![json!(1)]],
            Some(format!("{uri}/page/1")),
        );
        assert!(format!("{res:?}").contains("TrinoQueryResult"));
        assert!(res.current_row().is_none());

        let mut collected = Vec::new();
        while let Some(row) = res.next().await? {
            collected.push(row.get::<i32>(0)?);
        }
        assert_eq!(collected, vec![1, 2, 3]);
        assert!(res.next().await?.is_none());

        let mut failing = TrinoQueryResult::new(
            schema,
            vec![ColumnKind::Integer],
            page_client,
            Vec::new(),
            Some(format!("{uri}/page/err")),
        );
        assert!(failing.next().await.is_err());
        assert!(failing.next().await?.is_none());

        // StatementResponse::check_error without error_name
        let resp_no_name = StatementResponse {
            next_uri: None,
            columns: None,
            data: None,
            update_count: None,
            error: Some(TrinoError {
                message: "plain failure".to_string(),
                error_name: None,
            }),
        };
        assert_eq!(
            resp_no_name
                .check_error()
                .expect_err("expected error")
                .to_string(),
            "plain failure"
        );

        // PageClient with Bearer auth and invalid JSON response
        Mock::given(method("GET"))
            .and(path("/page/bad_json"))
            .and(wiremock::matchers::header(
                "Authorization",
                "Bearer secret-tok",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_string("not-json"))
            .mount(&mock)
            .await;
        let auth_client = PageClient {
            client: reqwest::Client::new(),
            user: "test".to_string(),
            auth: Auth::Bearer("secret-tok".to_string()),
        };
        assert!(
            auth_client
                .fetch_page(format!("{uri}/page/bad_json"))
                .await
                .is_err()
        );
        Ok(())
    }
}
