use crate::metadata;
use crate::results::DynamoDbQueryResult;
use aws_config::{AppName, Region};
use aws_credential_types::Credentials;
use aws_sdk_dynamodb::Client;
use aws_sdk_dynamodb::types::AttributeValue;
use file_type::FileType;
use rsql_driver::Error::IoError;
use rsql_driver::{Metadata, Result, ResultSchema, TypedConnection, TypedDriver, ValueRef};
use std::collections::HashMap;
use std::sync::Arc;
use url::Url;

const PACKAGE_NAME: &str = env!("CARGO_PKG_NAME");

/// Driver for AWS `DynamoDB` databases using the `aws-sdk-dynamodb` crate.
///
/// For a list of supported environment variables, see:
/// <https://docs.aws.amazon.com/sdkref/latest/guide/settings-reference.html#EVarSettings>.
#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "dynamodb"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let parameters: HashMap<String, String> = parsed_url.query_pairs().into_owned().collect();
        let sdk_config = aws_config::from_env().load().await;
        let mut config_builder = aws_sdk_dynamodb::config::Builder::from(&sdk_config);

        if let Ok(app_name) = AppName::new(PACKAGE_NAME) {
            config_builder = config_builder.app_name(app_name);
        }
        if let Some(credentials) = Self::credentials(&parsed_url, &parameters) {
            config_builder = config_builder.credentials_provider(credentials);
        }
        if let Some(region) = Self::region(&parameters) {
            config_builder = config_builder.region(region);
        }
        if parameters.contains_key("scheme") {
            let Some(endpoint_url) = Self::endpoint_url(&parsed_url, &parameters) else {
                return Err(IoError(
                    "Invalid DynamoDB URL; no endpoint url defined".to_string(),
                ));
            };
            config_builder = config_builder.endpoint_url(endpoint_url.as_str());
        }

        let config = config_builder.build();
        let client = Client::from_conf(config);

        Ok(Connection::new(url, client))
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

impl Driver {
    /// Extracts credentials from the URL and returns them as a `Credentials` object.
    /// If the URL does not contain credentials, returns `None` so the AWS SDK falls back to its
    /// standard environment and configuration providers.
    fn credentials(parsed_url: &Url, parameters: &HashMap<String, String>) -> Option<Credentials> {
        let username = parsed_url.username();
        if username.is_empty() {
            return None;
        }

        let access_key = username.to_string();
        let secret_key = parsed_url.password()?.to_string();
        let session_token = parameters.get("session_token").cloned();
        Some(Credentials::from_keys(
            access_key,
            secret_key,
            session_token,
        ))
    }

    /// Extracts the region from the URL query parameters and returns it as a `Region` object.
    /// If omitted, returns `None` so the AWS SDK falls back to its standard environment and
    /// configuration providers.
    fn region(parameters: &HashMap<String, String>) -> Option<Region> {
        parameters
            .get("region")
            .map(|region| Region::new(region.clone()))
    }

    /// Extracts the endpoint URL from the URL and returns it as a string.
    fn endpoint_url(parsed_url: &Url, parameters: &HashMap<String, String>) -> Option<String> {
        if let Some(host) = parsed_url.host_str() {
            let port = parsed_url.port().unwrap_or(443);
            let scheme = parameters
                .get("scheme")
                .cloned()
                .unwrap_or_else(|| "https".to_string());
            let endpoint_url = format!("{scheme}://{host}:{port}");
            Some(endpoint_url)
        } else {
            None
        }
    }
}

#[derive(Debug)]
pub struct Connection {
    url: String,
    client: Client,
}

impl Connection {
    pub(crate) fn new(url: &str, client: Client) -> Self {
        Self {
            url: url.to_string(),
            client,
        }
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = DynamoDbQueryResult;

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
        let dynamo_params = to_dynamodb_params(params);
        let mut rows: u64 = 0;
        let mut next_token: Option<String> = None;

        loop {
            let mut builder = self
                .client
                .execute_statement()
                .statement(sql)
                .set_next_token(next_token);
            if !dynamo_params.is_empty() {
                builder = builder.set_parameters(Some(dynamo_params.clone()));
            }
            let result = builder
                .send()
                .await
                .map_err(|error| IoError(format!("{error:?}")))?;

            let items_len = u64::try_from(result.items().len())?;
            rows = rows
                .checked_add(items_len)
                .ok_or_else(|| IoError("Integer overflow".to_string()))?;
            if let Some(token) = result.next_token {
                next_token = Some(token);
            } else {
                break;
            }
        }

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
        let dynamo_params = to_dynamodb_params(params);
        let mut next_token: Option<String> = None;

        // Fetch the first page (skipping any empty filtered scan windows so column names can be
        // discovered when items exist), then stream remaining pages lazily on demand.
        let items = loop {
            let mut builder = self
                .client
                .execute_statement()
                .statement(sql)
                .set_next_token(next_token);
            if !dynamo_params.is_empty() {
                builder = builder.set_parameters(Some(dynamo_params.clone()));
            }
            let result = builder
                .send()
                .await
                .map_err(|error| IoError(format!("{error:?}")))?;

            let page_items = result.items.unwrap_or_default();
            next_token = result.next_token;

            if !page_items.is_empty() || next_token.is_none() {
                break page_items;
            }
        };

        let schema = if let Some(first_item) = items.first() {
            let columns: Vec<String> = first_item.keys().cloned().collect();
            ResultSchema::from_names(columns)
        } else {
            ResultSchema::empty()
        };

        let (pager_sql, pager_params) = if next_token.is_some() {
            (sql.to_string(), dynamo_params)
        } else {
            (String::new(), Vec::new())
        };

        Ok(DynamoDbQueryResult::new(
            schema,
            self.client.clone(),
            pager_sql,
            pager_params,
            items,
            next_token,
        ))
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let mut metadata = Metadata::with_dialect(self.dialect());
        metadata::populate_metadata(&mut metadata, &self.client).await?;
        Ok(Arc::new(metadata))
    }
}

fn to_dynamodb_params(values: &[ValueRef<'_>]) -> Vec<AttributeValue> {
    let mut out = Vec::with_capacity(values.len());
    for value in values {
        let attr = match value {
            ValueRef::Null => AttributeValue::Null(true),
            ValueRef::Bool(v) => AttributeValue::Bool(*v),
            ValueRef::I8(v) => AttributeValue::N(v.to_string()),
            ValueRef::I16(v) => AttributeValue::N(v.to_string()),
            ValueRef::I32(v) => AttributeValue::N(v.to_string()),
            ValueRef::I64(v) => AttributeValue::N(v.to_string()),
            ValueRef::I128(v) => AttributeValue::N(v.to_string()),
            ValueRef::U8(v) => AttributeValue::N(v.to_string()),
            ValueRef::U16(v) => AttributeValue::N(v.to_string()),
            ValueRef::U32(v) => AttributeValue::N(v.to_string()),
            ValueRef::U64(v) => AttributeValue::N(v.to_string()),
            ValueRef::U128(v) => AttributeValue::N(v.to_string()),
            ValueRef::F32(v) => AttributeValue::N(v.to_string()),
            ValueRef::F64(v) => AttributeValue::N(v.to_string()),
            ValueRef::Str(v) => AttributeValue::S((*v).to_string()),
            ValueRef::Bytes(v) => {
                AttributeValue::B(aws_sdk_dynamodb::primitives::Blob::new((*v).to_vec()))
            }
            ValueRef::Decimal(v) => AttributeValue::N(v.to_string()),
            _ => AttributeValue::S(value.to_string()),
        };
        out.push(attr);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{
        ArrayRef, Driver as DynDriver, QueryResult, QueryResultExt, RowExt, TypedConnectionExt,
        Value,
    };
    use wiremock::matchers::{body_string_contains, header, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn test_url_helpers_and_driver_metadata() -> Result<()> {
        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "dynamodb");
        assert_eq!(DynDriver::identifier(&driver), "dynamodb");
        assert!(format!("{driver:?}").contains("Driver"));

        let file_type = FileType::from_bytes(b"plain");
        assert!(!TypedDriver::supports_file_type(&driver, file_type));
        assert!(!DynDriver::supports_file_type(&driver, file_type));

        let url_no_auth = Url::parse("dynamodb://localhost:8000")?;
        let empty_params = HashMap::new();
        assert!(Driver::credentials(&url_no_auth, &empty_params).is_none());
        assert!(Driver::region(&empty_params).is_none());
        assert_eq!(
            Driver::endpoint_url(&url_no_auth, &empty_params),
            Some("https://localhost:8000".to_string())
        );

        let url_user_only = Url::parse("dynamodb://user@localhost")?;
        assert!(Driver::credentials(&url_user_only, &empty_params).is_none());
        assert_eq!(
            Driver::endpoint_url(&url_user_only, &empty_params),
            Some("https://localhost:443".to_string())
        );

        let url_with_auth = Url::parse(
            "dynamodb://ak:sk@localhost:8000?region=us-west-2&scheme=http&session_token=tok",
        )?;
        let params: HashMap<String, String> = url_with_auth.query_pairs().into_owned().collect();
        let creds = Driver::credentials(&url_with_auth, &params)
            .ok_or_else(|| IoError("expected credentials".to_string()))?;
        assert_eq!(creds.access_key_id(), "ak");
        assert_eq!(creds.secret_access_key(), "sk");
        assert_eq!(creds.session_token(), Some("tok"));
        assert_eq!(
            Driver::region(&params).map(|r| r.as_ref().to_string()),
            Some("us-west-2".to_string())
        );
        assert_eq!(
            Driver::endpoint_url(&url_with_auth, &params),
            Some("http://localhost:8000".to_string())
        );

        let url_no_host = Url::parse("dynamodb:///path?scheme=http")?;
        assert!(Driver::endpoint_url(&url_no_host, &params).is_none());
        Ok(())
    }

    #[test]
    fn test_to_dynamodb_params_all_variants() {
        let bytes = [0x01u8, 0x02];
        let arr_items = [Value::I32(1)].into();
        let values = [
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
            ValueRef::Decimal(rust_decimal::Decimal::new(123, 2)),
            ValueRef::Date(jiff::civil::Date::constant(2024, 1, 2)),
            ValueRef::Array(ArrayRef::Owned(arr_items)),
        ];
        let attrs = to_dynamodb_params(&values);
        assert_eq!(attrs.len(), values.len());
        assert_eq!(attrs[0], AttributeValue::Null(true));
        assert_eq!(attrs[1], AttributeValue::Bool(true));
        assert_eq!(attrs[2], AttributeValue::N("-1".to_string()));
        assert_eq!(attrs[6], AttributeValue::N("-5".to_string()));
        assert_eq!(attrs[11], AttributeValue::N("5".to_string()));
        assert_eq!(attrs[12], AttributeValue::N("1.5".to_string()));
        assert_eq!(attrs[13], AttributeValue::N("2.5".to_string()));
        assert_eq!(attrs[14], AttributeValue::S("hello".to_string()));
        assert_eq!(
            attrs[15],
            AttributeValue::B(aws_sdk_dynamodb::primitives::Blob::new(vec![0x01, 0x02]))
        );
        assert_eq!(attrs[16], AttributeValue::N("1.23".to_string()));
        assert_eq!(attrs[17], AttributeValue::S("2024-01-02".to_string()));
        assert!(matches!(attrs[18], AttributeValue::S(_)));
    }

    #[tokio::test]
    async fn test_connect_errors_and_default_config() -> Result<()> {
        assert!(TypedDriver::connect(&Driver, "://invalid").await.is_err());
        assert!(
            TypedDriver::connect(&Driver, "dynamodb:///no-host?scheme=http")
                .await
                .is_err()
        );
        let conn = TypedDriver::connect(&Driver, "dynamodb://localhost").await?;
        assert_eq!(conn.url(), "dynamodb://localhost");
        assert!(format!("{conn:?}").contains("Connection"));
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_and_query_against_mock() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        // ExecuteStatement: paged execute with params
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ExecuteStatement"))
            .and(body_string_contains("EXEC_PAGED"))
            .and(body_string_contains("exec_p2"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"Items":[{"id":{"N":"2"}}]}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ExecuteStatement"))
            .and(body_string_contains("EXEC_PAGED"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"Items":[{"id":{"N":"1"}}],"NextToken":"exec_p2"}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;

        // ExecuteStatement: query with empty first page -> non-empty second page -> third page
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ExecuteStatement"))
            .and(body_string_contains("QUERY_SKIP"))
            .and(body_string_contains("qp3"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"Items":[{"id":{"N":"20"}}]}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ExecuteStatement"))
            .and(body_string_contains("QUERY_SKIP"))
            .and(body_string_contains("qp2"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"Items":[{"id":{"N":"10"}}],"NextToken":"qp3"}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ExecuteStatement"))
            .and(body_string_contains("QUERY_SKIP"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"Items":[],"NextToken":"qp2"}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;

        // Empty query result & error
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ExecuteStatement"))
            .and(body_string_contains("QUERY_EMPTY"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(r#"{"Items":[]}"#, "application/x-amz-json-1.0"),
            )
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ExecuteStatement"))
            .and(body_string_contains("FAIL_SQL"))
            .respond_with(ResponseTemplate::new(400).set_body_raw(
                r#"{"__type":"ValidationException","message":"bad sql"}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;

        let url = format!(
            "dynamodb://ak:sk@{}:{}?region=us-east-1&scheme=http",
            addr.ip(),
            addr.port()
        );
        let dyn_conn = DynDriver::connect(&Driver, &url).await?;
        assert_eq!(dyn_conn.url(), url);

        let mut conn = TypedDriver::connect(&Driver, &url).await?;
        assert_eq!(conn.execute("EXEC_PAGED WHERE k = ?", &[&"v"]).await?, 2);
        assert!(conn.execute("FAIL_SQL", &[]).await.is_err());

        let mut res = conn.query("QUERY_SKIP WHERE k = ?", &[&1i32]).await?;
        let r1 = res
            .next()
            .await?
            .ok_or_else(|| IoError("expected row 1".to_string()))?;
        assert_eq!(r1.get::<i128>(0)?, 10);
        let r2 = res
            .next()
            .await?
            .ok_or_else(|| IoError("expected row 2".to_string()))?;
        assert_eq!(r2.get::<i128>(0)?, 20);
        assert!(res.next().await?.is_none());
        drop(res);

        let mut empty_res = conn.query("QUERY_EMPTY", &[]).await?;
        assert!(empty_res.schema().is_empty());
        assert!(empty_res.next().await?.is_none());
        drop(empty_res);
        assert!(conn.query("FAIL_SQL", &[]).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_metadata_against_mock() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ListTables"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"TableNames":["users","no_desc"]}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.DescribeTable"))
            .and(body_string_contains("users"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"Table":{"TableName":"users","AttributeDefinitions":[{"AttributeName":"id","AttributeType":"N"},{"AttributeName":"name","AttributeType":"S"}],"KeySchema":[{"AttributeName":"id","KeyType":"HASH"},{"AttributeName":"name","KeyType":"RANGE"}]}}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.DescribeTable"))
            .and(body_string_contains("no_desc"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("{}", "application/x-amz-json-1.0"),
            )
            .mount(&mock)
            .await;

        let url = format!(
            "dynamodb://ak:sk@{}:{}?region=us-east-1&scheme=http",
            addr.ip(),
            addr.port()
        );
        let mut conn = TypedDriver::connect(&Driver, &url).await?;

        let metadata = conn.metadata().await?;
        let schema = metadata
            .current_catalog()
            .and_then(|c| c.current_schema())
            .ok_or_else(|| IoError("missing schema".to_string()))?;
        let users = schema
            .get("users")
            .ok_or_else(|| IoError("missing users table".to_string()))?;
        assert_eq!(users.columns().len(), 2);
        assert_eq!(users.indexes().count(), 2);
        assert!(schema.get("no_desc").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_metadata_error_paths() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ListTables"))
            .respond_with(ResponseTemplate::new(400).set_body_raw(
                r#"{"__type":"AccessDeniedException","message":"denied"}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;

        let url = format!(
            "dynamodb://ak:sk@{}:{}?region=us-east-1&scheme=http",
            addr.ip(),
            addr.port()
        );
        let mut conn = TypedDriver::connect(&Driver, &url).await?;
        assert!(conn.metadata().await.is_err());

        let mock2 = MockServer::start().await;
        let addr2 = mock2.address();
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ListTables"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(r#"{"TableNames":["users"]}"#, "application/x-amz-json-1.0"),
            )
            .mount(&mock2)
            .await;
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.DescribeTable"))
            .respond_with(ResponseTemplate::new(400).set_body_raw(
                r#"{"__type":"ResourceNotFoundException","message":"missing"}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock2)
            .await;

        let url2 = format!(
            "dynamodb://ak:sk@{}:{}?region=us-east-1&scheme=http",
            addr2.ip(),
            addr2.port()
        );
        let mut conn2 = TypedDriver::connect(&Driver, &url2).await?;
        assert!(conn2.metadata().await.is_err());
        Ok(())
    }
}
