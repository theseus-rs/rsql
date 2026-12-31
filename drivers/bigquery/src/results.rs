use crate::auth::AuthProvider;
use crate::connection::{encode_path_segment, format_reqwest_error, sensitive_auth_header};
use crate::convert::{ColumnSpec, TableFieldSchema};
use reqwest::header::AUTHORIZATION;
use rsql_driver::{
    Error, QueryResult, Result, ResultSchema, Row, TypedQueryResult, Value, ValueRef,
};
use serde::Deserialize;
use serde_json::Value as JsonValue;
use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};

const MAX_CONSECUTIVE_EMPTY_PAGES: usize = 100;
const MAX_RESULT_PAGES: usize = 100_000;

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct JobReference {
    #[serde(rename = "jobId")]
    pub(crate) job_id: String,
    pub(crate) location: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct TableSchema {
    #[serde(default)]
    pub(crate) fields: Vec<TableFieldSchema>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TableCell {
    #[serde(default)]
    pub(crate) v: JsonValue,
}

#[derive(Debug, Deserialize)]
pub(crate) struct TableRow {
    #[serde(default)]
    pub(crate) f: Vec<TableCell>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct QueryResponse {
    #[serde(rename = "jobReference")]
    pub(crate) job_reference: Option<JobReference>,
    pub(crate) schema: Option<TableSchema>,
    #[serde(default)]
    pub(crate) rows: Vec<TableRow>,
    #[serde(rename = "pageToken")]
    pub(crate) page_token: Option<String>,
    #[serde(rename = "jobComplete", default = "default_true")]
    pub(crate) job_complete: bool,
    #[serde(rename = "numDmlAffectedRows")]
    pub(crate) num_dml_affected_rows: Option<String>,
    #[serde(default)]
    pub(crate) errors: Vec<BigQueryErrorProto>,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub(crate) struct BigQueryErrorProto {
    pub(crate) reason: Option<String>,
    pub(crate) message: Option<String>,
}

impl QueryResponse {
    pub(crate) fn check_errors(&self) -> Result<()> {
        if let Some(first) = self.errors.first() {
            let msg = match (&first.reason, &first.message) {
                (Some(reason), Some(message)) => format!("{reason}: {message}"),
                (None, Some(message)) => message.clone(),
                (Some(reason), None) => reason.clone(),
                (None, None) => "BigQuery query error".to_string(),
            };
            return Err(Error::io(msg));
        }
        Ok(())
    }
}

/// Active `BigQuery` row supporting zero-copy scalar borrowing and lazy owned caching for `BYTES`,
/// `ARRAY`, and `STRUCT` cells.
#[derive(Debug)]
pub struct BigQueryRow {
    schema: Arc<ResultSchema>,
    specs: Arc<[ColumnSpec]>,
    cells: Vec<TableCell>,
    extras: OnceLock<Vec<OnceLock<Option<Value>>>>,
}

impl BigQueryRow {
    const fn new(
        schema: Arc<ResultSchema>,
        specs: Arc<[ColumnSpec]>,
        cells: Vec<TableCell>,
    ) -> Self {
        Self {
            schema,
            specs,
            cells,
            extras: OnceLock::new(),
        }
    }

    fn replace_cells(&mut self, cells: Vec<TableCell>) {
        self.cells = cells;
        if let Some(slots) = self.extras.get_mut() {
            for slot in slots {
                drop(slot.take());
            }
        }
    }
}

impl Row for BigQueryRow {
    fn schema(&self) -> &ResultSchema {
        &self.schema
    }

    fn len(&self) -> usize {
        self.specs.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let Some(spec) = self.specs.get(index) else {
            return Err(Error::decode(format!("column index {index} out of bounds")));
        };
        if let Some(slots) = self.extras.get()
            && let Some(slot) = slots.get(index)
            && let Some(cached) = slot.get()
        {
            return Ok(cached.as_ref().map_or(ValueRef::Null, Value::as_ref));
        }
        let Some(cell) = self.cells.get(index) else {
            return Ok(ValueRef::Null);
        };
        if cell.v.is_null() {
            return Ok(ValueRef::Null);
        }
        if spec.needs_owned_cache() {
            let owned = spec.decode_owned(&cell.v)?;
            let slots = self.extras.get_or_init(|| {
                let mut vec = Vec::with_capacity(self.specs.len());
                vec.resize_with(self.specs.len(), OnceLock::new);
                vec
            });
            let slot = slots
                .get(index)
                .ok_or_else(|| Error::decode(format!("column index {index} out of bounds")))?;
            let stored = slot.get_or_init(|| Some(owned));
            return Ok(stored.as_ref().map_or(ValueRef::Null, Value::as_ref));
        }
        spec.decode_value_ref(&cell.v)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct PageClient {
    pub(crate) client: reqwest::Client,
    pub(crate) base_url: String,
    pub(crate) project: String,
    pub(crate) location: Option<String>,
    pub(crate) auth: AuthProvider,
}

impl PageClient {
    pub(crate) async fn get_query_results(
        self,
        job_id: String,
        page_token: Option<String>,
    ) -> Result<QueryResponse> {
        let encoded_project = encode_path_segment(&self.project);
        let encoded_job_id = encode_path_segment(&job_id);
        let url = format!(
            "{}/bigquery/v2/projects/{encoded_project}/queries/{encoded_job_id}",
            self.base_url
        );
        let mut request = self.client.get(&url);
        let mut query_params: Vec<(&str, String)> = Vec::new();
        if let Some(token) = page_token
            && !token.is_empty()
        {
            query_params.push(("pageToken", token));
        }
        if let Some(location) = &self.location {
            query_params.push(("location", location.clone()));
        }
        if !query_params.is_empty() {
            request = request.query(&query_params);
        }
        if let Some(header) = self.auth.authorization_header(&self.client).await? {
            request = request.header(AUTHORIZATION, sensitive_auth_header(&header)?);
        }
        let response = request
            .send()
            .await
            .map_err(|error| Error::io(format_reqwest_error(error)))?;
        let status = response.status();
        if !status.is_success() {
            let body = crate::connection::read_bounded_error_text(response).await;
            return Err(Error::io(format!("BigQuery HTTP {status}: {body}")));
        }
        let parsed: QueryResponse =
            crate::connection::read_bounded_json(response, "BigQuery response").await?;
        parsed.check_errors()?;
        Ok(parsed)
    }

    pub(crate) async fn cancel_job(self, job_id: String) {
        let encoded_project = encode_path_segment(&self.project);
        let encoded_job_id = encode_path_segment(&job_id);
        let url = format!(
            "{}/bigquery/v2/projects/{encoded_project}/jobs/{encoded_job_id}/cancel",
            self.base_url
        );
        let mut request = self.client.post(&url);
        if let Some(location) = &self.location {
            request = request.query(&[("location", location.as_str())]);
        }
        if let Ok(Some(header)) = self.auth.authorization_header(&self.client).await
            && let Ok(val) = sensitive_auth_header(&header)
        {
            request = request.header(AUTHORIZATION, val);
        }
        drop(request.send().await);
    }
}

type PageFuture = Pin<Box<dyn Future<Output = Result<(Vec<TableRow>, Option<String>)>> + Send>>;

/// Streaming `BigQuery` query result that fetches subsequent `pageToken` pages lazily on demand.
pub struct BigQueryQueryResult {
    schema: Arc<ResultSchema>,
    specs: Arc<[ColumnSpec]>,
    page_client: PageClient,
    job_id: Option<String>,
    page_token: Option<String>,
    pending_rows: VecDeque<TableRow>,
    in_flight: Option<PageFuture>,
    current: Option<BigQueryRow>,
    seen_tokens: HashSet<String>,
    pages_fetched: usize,
    empty_pages: usize,
    done: bool,
}

impl std::fmt::Debug for BigQueryQueryResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BigQueryQueryResult")
            .field("schema", &self.schema)
            .field("pending_rows", &self.pending_rows.len())
            .field("has_page_token", &self.page_token.is_some())
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

impl BigQueryQueryResult {
    pub(crate) fn new(
        schema: Arc<ResultSchema>,
        specs: Vec<ColumnSpec>,
        page_client: PageClient,
        job_id: Option<String>,
        initial_rows: Vec<TableRow>,
        page_token: Option<String>,
    ) -> Self {
        Self {
            schema,
            specs: Arc::from(specs),
            page_client,
            job_id,
            page_token: page_token.filter(|token| !token.is_empty()),
            pending_rows: VecDeque::from(initial_rows),
            in_flight: None,
            current: None,
            seen_tokens: HashSet::new(),
            pages_fetched: 0,
            empty_pages: 0,
            done: false,
        }
    }
}

impl QueryResult for BigQueryQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if this.done {
            return Poll::Ready(Ok(false));
        }

        loop {
            if let Some(row) = this.pending_rows.pop_front() {
                if let Some(current) = this.current.as_mut() {
                    current.replace_cells(row.f);
                } else {
                    this.current = Some(BigQueryRow::new(
                        Arc::clone(&this.schema),
                        Arc::clone(&this.specs),
                        row.f,
                    ));
                }
                return Poll::Ready(Ok(true));
            }

            let fut = if let Some(fut) = this.in_flight.as_mut() {
                fut
            } else {
                let Some(page_token) = this.page_token.take() else {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Ok(false));
                };
                let Some(job_id) = this.job_id.clone() else {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Err(Error::io(
                        "BigQuery response included pageToken without jobReference",
                    )));
                };
                if !this.seen_tokens.insert(page_token.clone()) {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Err(Error::io(
                        "BigQuery pagination returned duplicate pageToken",
                    )));
                }
                this.pages_fetched = this.pages_fetched.saturating_add(1);
                if this.pages_fetched > MAX_RESULT_PAGES {
                    this.current = None;
                    this.done = true;
                    return Poll::Ready(Err(Error::io(format!(
                        "BigQuery result exceeded maximum page count ({MAX_RESULT_PAGES})"
                    ))));
                }
                let page_client = this.page_client.clone();
                this.in_flight.insert(Box::pin(async move {
                    let resp = page_client
                        .get_query_results(job_id, Some(page_token))
                        .await?;
                    Ok((resp.rows, resp.page_token))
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
                Poll::Ready(Ok((rows, next_token))) => {
                    this.in_flight = None;
                    this.page_token = next_token.filter(|token| !token.is_empty());
                    if rows.is_empty() {
                        this.empty_pages += 1;
                        if this.empty_pages >= MAX_CONSECUTIVE_EMPTY_PAGES
                            && this.page_token.is_some()
                        {
                            this.page_token = None;
                            this.current = None;
                            this.done = true;
                            return Poll::Ready(Err(Error::io(
                                "BigQuery returned too many consecutive empty pages".to_string(),
                            )));
                        }
                    } else {
                        this.empty_pages = 0;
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

impl TypedQueryResult for BigQueryQueryResult {
    type Row<'r>
        = BigQueryRow
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&BigQueryRow> {
        self.current.as_ref()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{ColumnInfo, DataType, QueryResultExt, RowExt};
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn test_bigquery_row_scalar_and_cached_complex() -> Result<()> {
        let specs: Arc<[ColumnSpec]> = Arc::from(vec![
            ColumnSpec::from_field(&TableFieldSchema {
                name: "id".to_string(),
                field_type: "INT64".to_string(),
                mode: None,
                fields: Vec::new(),
            }),
            ColumnSpec::from_field(&TableFieldSchema {
                name: "payload".to_string(),
                field_type: "BYTES".to_string(),
                mode: None,
                fields: Vec::new(),
            }),
            ColumnSpec::from_field(&TableFieldSchema {
                name: "opt".to_string(),
                field_type: "STRING".to_string(),
                mode: None,
                fields: Vec::new(),
            }),
        ]);
        let schema = ResultSchema::new(vec![
            ColumnInfo::with_type("id", DataType::I64, "INT64", None),
            ColumnInfo::with_type("payload", DataType::Bytes, "BYTES", None),
            ColumnInfo::with_type("opt", DataType::Str, "STRING", None),
        ]);

        let mut row = BigQueryRow::new(
            schema,
            specs,
            vec![TableCell { v: json!("7") }, TableCell { v: json!("aGk=") }],
        );
        assert_eq!(row.schema().len(), 3);
        assert_eq!(row.len(), 3);
        assert_eq!(row.get::<i64>(0)?, 7);
        assert_eq!(row.get_ref(1)?.into_owned(), Value::Bytes(b"hi".to_vec()));
        // Cache hit on second read
        assert_eq!(row.get_ref(1)?.into_owned(), Value::Bytes(b"hi".to_vec()));
        assert_eq!(row.get_ref(2)?, ValueRef::Null);
        assert!(row.get_ref(99).is_err());

        row.replace_cells(vec![
            TableCell { v: json!("8") },
            TableCell { v: json!("eW8=") },
            TableCell { v: json!("ok") },
        ]);
        assert_eq!(row.get::<i64>(0)?, 8);
        assert_eq!(row.get_ref(1)?.into_owned(), Value::Bytes(b"yo".to_vec()));
        assert_eq!(row.get::<&str>(2)?, "ok");
        // A shorter cache must fail cleanly instead of indexing past the last slot.
        row.extras.get_mut().expect("populated cache").clear();
        assert!(row.get_ref(1).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_bigquery_query_result_paging_and_errors() -> Result<()> {
        let mock = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/p1/queries/job1"))
            .and(query_param("pageToken", "tok2"))
            .and(query_param("location", "US"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jobComplete": true,
                "rows": [{"f": [{"v": "2"}]}]
            })))
            .mount(&mock)
            .await;

        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/p1/queries/job_err"))
            .respond_with(ResponseTemplate::new(500).set_body_string("internal"))
            .mount(&mock)
            .await;

        let schema = ResultSchema::from_names(["id"]);
        let specs = vec![ColumnSpec::from_field(&TableFieldSchema {
            name: "id".to_string(),
            field_type: "INT64".to_string(),
            mode: None,
            fields: Vec::new(),
        })];
        let page_client = PageClient {
            client: crate::connection::test_http_client(),
            base_url: mock.uri(),
            project: "p1".to_string(),
            location: Some("US".to_string()),
            auth: AuthProvider::None,
        };

        let mut qr = BigQueryQueryResult::new(
            Arc::clone(&schema),
            specs.clone(),
            page_client.clone(),
            Some("job1".to_string()),
            vec![TableRow {
                f: vec![TableCell { v: json!("1") }],
            }],
            Some("tok2".to_string()),
        );
        assert!(format!("{qr:?}").contains("BigQueryQueryResult"));
        assert!(qr.current_row().is_none());

        let mut out = Vec::new();
        while let Some(row) = qr.next().await? {
            out.push(row.get::<i64>(0)?);
        }
        assert_eq!(out, vec![1, 2]);
        assert!(qr.next().await?.is_none());

        let mut failing = BigQueryQueryResult::new(
            schema,
            specs,
            page_client,
            Some("job_err".to_string()),
            Vec::new(),
            Some("tok".to_string()),
        );
        assert!(failing.next().await.is_err());
        assert!(failing.next().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_query_response_errors_and_auth_page_client() -> Result<()> {
        let mock = MockServer::start().await;

        // Exercise default_true deserialization and all check_errors arms
        let default_resp: QueryResponse = serde_json::from_str("{}").expect("empty response");
        assert!(default_resp.job_complete);
        default_resp.check_errors()?;

        for (reason, message, expected) in [
            (None, Some("only msg"), "only msg"),
            (Some("onlyReason"), None, "onlyReason"),
            (None, None, "BigQuery query error"),
        ] {
            let resp = QueryResponse {
                schema: None,
                rows: Vec::new(),
                job_reference: None,
                page_token: None,
                job_complete: true,
                num_dml_affected_rows: None,
                errors: vec![BigQueryErrorProto {
                    reason: reason.map(str::to_string),
                    message: message.map(str::to_string),
                }],
            };
            assert_eq!(
                resp.check_errors().expect_err("expected error").to_string(),
                expected
            );
        }

        // PageClient with auth header and invalid JSON response
        Mock::given(method("GET"))
            .and(path("/bigquery/v2/projects/p1/queries/job_bad"))
            .and(wiremock::matchers::header("Authorization", "Bearer tok"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{bad-json"))
            .mount(&mock)
            .await;
        let auth_client = PageClient {
            client: crate::connection::test_http_client(),
            base_url: mock.uri(),
            project: "p1".to_string(),
            location: None,
            auth: AuthProvider::StaticBearer("tok".to_string()),
        };
        assert!(
            auth_client
                .get_query_results("job_bad".to_string(), None)
                .await
                .is_err()
        );
        Ok(())
    }
}
