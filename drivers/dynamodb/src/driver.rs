use crate::metadata;
use crate::results::DynamoDbQueryResult;
use aws_config::{AppName, Region};
use aws_credential_types::Credentials;
use aws_sdk_dynamodb::Client;
use aws_sdk_dynamodb::config::timeout::TimeoutConfig;
use aws_sdk_dynamodb::types::AttributeValue;
use file_type::FileType;
use rsql_driver::{
    Error, Metadata, Result, ResultSchema, TypedConnection, TypedDriver, ValueRef, percent_decode,
    redact_url, validate_http_scheme,
};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use url::{Host, Url};

const PACKAGE_NAME: &str = env!("CARGO_PKG_NAME");
const MAX_EMPTY_SCAN_PAGES: usize = 100;
const MAX_STATEMENT_PAGES: usize = 10_000;
const DEFAULT_SCAN_SCHEMA_PAGES: usize = 1;
const MAX_SCAN_SCHEMA_PAGES: usize = 100;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(60);
const OPERATION_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(60);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(300);

/// Driver for AWS `DynamoDB` databases using the `aws-sdk-dynamodb` crate.
///
/// For a list of supported environment variables, see:
/// <https://docs.aws.amazon.com/sdkref/latest/guide/settings-reference.html#EVarSettings>.
///
/// # Streaming Schema Discovery
/// `DynamoDB` items are schemaless and may carry different attributes across pages. By default,
/// [`Connection::query_refs`] discovers the result [`ResultSchema`] from the first non-empty page
/// and streams subsequent pages lazily (attributes appearing for the first time on later pages are
/// not added retroactively to the fixed schema). Pass `?scan_schema_pages=<N>` (`1..=100`) to
/// pre-scan up to `N` non-empty pages when inferring the union schema.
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
        let scan_schema_pages = Self::scan_schema_pages(&parameters)?;
        if parameters.contains_key("scheme") && parsed_url.host_str().is_none() {
            return Err(Error::invalid_url(
                "Invalid DynamoDB URL; scheme requires a host".to_string(),
            ));
        }
        let credentials = Self::credentials(&parsed_url, &parameters)?;
        let region = Self::region(&parameters)?;
        let endpoint_url = Self::endpoint_url(&parsed_url, &parameters)?;
        let use_ambient_credentials = Self::use_ambient_credentials(&parsed_url)?;
        if credentials.is_none() && use_ambient_credentials == Some(false) {
            return Err(Error::invalid_url(
                "DynamoDB use_ambient_credentials=false requires explicit access key and secret key in URL",
            ));
        }
        let use_ambient = use_ambient_credentials.unwrap_or(false);
        if let Some(endpoint) = &endpoint_url
            && credentials.is_none()
        {
            if endpoint.starts_with("http://") && !is_loopback_host(&parsed_url) {
                return Err(Error::invalid_url(
                    "Refusing to send ambient AWS credentials over cleartext HTTP to a non-loopback DynamoDB endpoint; provide explicit URL credentials or use scheme=https",
                ));
            }
            if !use_ambient && !is_trusted_aws_host(&parsed_url) {
                return Err(Error::invalid_url(
                    "Refusing to send ambient AWS credentials to non-AWS DynamoDB endpoint; provide explicit URL credentials or pass ?use_ambient_credentials=true",
                ));
            }
        }

        let mut config_loader = aws_config::from_env();
        if let Some(credentials) = credentials {
            config_loader = config_loader.credentials_provider(credentials);
        }
        if let Some(region) = region {
            config_loader = config_loader.region(region);
        }
        let sdk_config = config_loader.load().await;
        let timeout_config = TimeoutConfig::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .operation_attempt_timeout(OPERATION_ATTEMPT_TIMEOUT)
            .operation_timeout(OPERATION_TIMEOUT)
            .build();
        let mut config_builder =
            aws_sdk_dynamodb::config::Builder::from(&sdk_config).timeout_config(timeout_config);

        config_builder.set_app_name(AppName::new(PACKAGE_NAME).ok());
        if let Some(endpoint_url) = endpoint_url {
            config_builder = config_builder.endpoint_url(endpoint_url.as_str());
        }

        let config = config_builder.build();
        let client = Client::from_conf(config);

        Ok(Connection::with_scan_schema_pages(
            url,
            client,
            scan_schema_pages,
        ))
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

impl Driver {
    /// Extracts credentials from the URL and returns them as a `Credentials` object.
    /// If the URL does not contain credentials, returns `None` so the AWS SDK falls back to its
    /// standard environment and configuration providers. Rejects partial credentials (such as a
    /// username without a password, password without username, or `session_token` without explicit
    /// keys).
    fn credentials(
        parsed_url: &Url,
        parameters: &HashMap<String, String>,
    ) -> Result<Option<Credentials>> {
        let username = parsed_url.username();
        let password = parsed_url.password();
        let session_token = parameters.get("session_token").cloned();

        if username.is_empty() && password.is_none() {
            if session_token.is_some() {
                return Err(Error::invalid_url(
                    "DynamoDB session_token requires explicit access key and secret key in URL",
                ));
            }
            return Ok(None);
        }
        if username.is_empty() || password.is_none() {
            return Err(Error::invalid_url(
                "DynamoDB URL credentials must specify both access key and secret key",
            ));
        }

        let access_key = percent_decode(username).into_owned();
        let secret_key = percent_decode(password.unwrap_or_default()).into_owned();
        Ok(Some(Credentials::from_keys(
            access_key,
            secret_key,
            session_token,
        )))
    }

    /// Extracts the region from the URL query parameters and returns it as a `Region` object.
    /// If omitted, returns `None` so the AWS SDK falls back to its standard environment and
    /// configuration providers.
    fn region(parameters: &HashMap<String, String>) -> Result<Option<Region>> {
        match parameters.get("region") {
            Some(region) => {
                if !is_valid_dns_label(region) {
                    return Err(Error::invalid_url(format!(
                        "Invalid DynamoDB AWS region '{region}'; expected a single lowercase DNS label (1..=63 ASCII [a-z0-9-])"
                    )));
                }
                Ok(Some(Region::new(region.clone())))
            }
            None => Ok(None),
        }
    }

    /// Extracts the endpoint URL from the URL and returns it as a string.
    fn endpoint_url(
        parsed_url: &Url,
        parameters: &HashMap<String, String>,
    ) -> Result<Option<String>> {
        if let Some(host) = parsed_url.host_str() {
            let raw_scheme = parameters.get("scheme").map_or("https", String::as_str);
            let scheme = validate_http_scheme(raw_scheme)?;
            let default_port = if scheme == "http" { 80 } else { 443 };
            let port = parsed_url.port().unwrap_or(default_port);
            let endpoint_url = format!("{scheme}://{host}:{port}");
            Ok(Some(endpoint_url))
        } else {
            Ok(None)
        }
    }

    fn use_ambient_credentials(parsed_url: &Url) -> Result<Option<bool>> {
        let mut parsed_flag: Option<bool> = None;
        for (name, value) in parsed_url.query_pairs() {
            if name == "use_ambient_credentials" {
                let flag = match value.to_ascii_lowercase().as_str() {
                    "true" | "1" => true,
                    "false" | "0" => false,
                    _ => {
                        return Err(Error::invalid_url(format!(
                            "invalid use_ambient_credentials value '{value}'; expected true or false"
                        )));
                    }
                };
                if parsed_flag.replace(flag).is_some() {
                    return Err(Error::invalid_url(
                        "use_ambient_credentials may only be specified once".to_string(),
                    ));
                }
            }
        }
        Ok(parsed_flag)
    }

    fn scan_schema_pages(parameters: &HashMap<String, String>) -> Result<usize> {
        match parameters.get("scan_schema_pages") {
            None => Ok(DEFAULT_SCAN_SCHEMA_PAGES),
            Some(raw) => {
                let pages: usize = raw.parse().map_err(|error| {
                    Error::invalid_url(format!(
                        "invalid DynamoDB scan_schema_pages '{raw}': {error}"
                    ))
                })?;
                if pages == 0 || pages > MAX_SCAN_SCHEMA_PAGES {
                    return Err(Error::invalid_url(format!(
                        "DynamoDB scan_schema_pages must be between 1 and {MAX_SCAN_SCHEMA_PAGES}"
                    )));
                }
                Ok(pages)
            }
        }
    }
}

fn is_loopback_host(parsed_url: &Url) -> bool {
    match parsed_url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(domain)) => {
            if let Ok(ip) = domain.parse::<std::net::IpAddr>() {
                return ip.is_loopback();
            }
            let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
            normalized == "localhost" || normalized.ends_with(".localhost")
        }
        None => false,
    }
}

fn is_valid_dns_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 63
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn is_trusted_aws_host(parsed_url: &Url) -> bool {
    if is_loopback_host(parsed_url) {
        return true;
    }
    if let Some(Host::Domain(domain)) = parsed_url.host() {
        let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
        let rest = normalized
            .strip_suffix(".amazonaws.com")
            .or_else(|| normalized.strip_suffix(".amazonaws.com.cn"))
            .or_else(|| normalized.strip_suffix(".api.aws"));
        if let Some(prefix) = rest {
            let labels: Vec<&str> = prefix.split('.').collect();
            return match labels.as_slice() {
                ["dynamodb" | "dynamodb-fips", region] => is_valid_dns_label(region),
                [vpce_prefix @ .., "dynamodb", region, "vpce"]
                    if !vpce_prefix.is_empty()
                        && vpce_prefix.iter().all(|l| is_valid_dns_label(l)) =>
                {
                    is_valid_dns_label(region)
                }
                _ => false,
            };
        }
    }
    false
}

pub struct Connection {
    url: String,
    client: Client,
    scan_schema_pages: usize,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .finish_non_exhaustive()
    }
}

impl Connection {
    #[expect(
        dead_code,
        reason = "convenience constructor kept for internal callers"
    )]
    pub(crate) fn new(url: &str, client: Client) -> Self {
        Self::with_scan_schema_pages(url, client, DEFAULT_SCAN_SCHEMA_PAGES)
    }

    pub(crate) fn with_scan_schema_pages(
        url: &str,
        client: Client,
        scan_schema_pages: usize,
    ) -> Self {
        Self {
            url: url.to_string(),
            client,
            scan_schema_pages: scan_schema_pages.clamp(1, MAX_SCAN_SCHEMA_PAGES),
        }
    }
}

fn add_item_count(rows: u64, items: usize) -> Result<u64> {
    rows.checked_add(u64::try_from(items)?)
        .ok_or_else(|| Error::io("Integer overflow"))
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
        let dynamo_params = to_dynamodb_params(params)?;
        let mut rows: u64 = 0;
        let mut next_token: Option<String> = None;
        let mut seen_tokens: HashSet<String> = HashSet::new();
        let mut empty_pages = 0usize;
        let mut pages_fetched = 0usize;

        loop {
            pages_fetched += 1;
            if pages_fetched > MAX_STATEMENT_PAGES {
                return Err(Error::io(format!(
                    "DynamoDB ExecuteStatement exceeded maximum page limit ({MAX_STATEMENT_PAGES})"
                )));
            }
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
                .map_err(|error| Error::io(format!("{error:?}")))?;

            let page_len = result.items().len();
            rows = add_item_count(rows, page_len)?;
            let token = result.next_token.filter(|t| !t.is_empty());
            if let Some(token) = token {
                if !seen_tokens.insert(token.clone()) {
                    return Err(Error::io(
                        "DynamoDB ExecuteStatement returned a repeated pagination token",
                    ));
                }
                if page_len == 0 {
                    empty_pages += 1;
                    if empty_pages >= MAX_EMPTY_SCAN_PAGES {
                        return Err(Error::io(
                            "DynamoDB ExecuteStatement returned too many consecutive empty pages",
                        ));
                    }
                } else {
                    empty_pages = 0;
                }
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
        let dynamo_params = to_dynamodb_params(params)?;
        let mut next_token: Option<String> = None;
        let mut seen_tokens: HashSet<String> = HashSet::new();
        let mut empty_pages = 0usize;
        let mut non_empty_pages = 0usize;
        let mut pages_fetched = 0usize;
        let mut items = Vec::new();

        // Fetch up to `scan_schema_pages` non-empty pages (skipping empty filtered scan windows)
        // to infer the ResultSchema, then stream remaining pages lazily on demand.
        loop {
            pages_fetched += 1;
            if pages_fetched > MAX_STATEMENT_PAGES {
                return Err(Error::io(format!(
                    "DynamoDB ExecuteStatement exceeded maximum page limit ({MAX_STATEMENT_PAGES})"
                )));
            }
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
                .map_err(|error| Error::io(format!("{error:?}")))?;

            let page_items = result.items.unwrap_or_default();
            next_token = result.next_token.filter(|t| !t.is_empty());
            if let Some(token) = &next_token
                && !seen_tokens.insert(token.clone())
            {
                return Err(Error::io(
                    "DynamoDB ExecuteStatement returned a repeated pagination token",
                ));
            }

            if page_items.is_empty() {
                if next_token.is_none() {
                    break;
                }
                empty_pages += 1;
                if empty_pages >= MAX_EMPTY_SCAN_PAGES {
                    return Err(Error::io(
                        "DynamoDB ExecuteStatement returned too many consecutive empty scan pages",
                    ));
                }
            } else {
                empty_pages = 0;
                non_empty_pages += 1;
                items.extend(page_items);
                if non_empty_pages >= self.scan_schema_pages || next_token.is_none() {
                    break;
                }
            }
        }

        // Build a deterministic sorted union of attribute keys across all items in the scanned
        // initial pages.
        let schema = if items.is_empty() {
            ResultSchema::empty()
        } else {
            let mut column_set = BTreeSet::new();
            for item in &items {
                #[expect(
                    clippy::iter_over_hash_type,
                    reason = "inserting keys into BTreeSet produces deterministic sorted order"
                )]
                for key in item.keys() {
                    column_set.insert(key.clone());
                }
            }
            let columns: Vec<String> = column_set.into_iter().collect();
            ResultSchema::from_names(columns)
        };

        let (pager_sql, pager_params) = if next_token.is_some() {
            (sql.to_string(), dynamo_params)
        } else {
            (String::new(), Vec::new())
        };

        Ok(DynamoDbQueryResult::with_pagination_state(
            schema,
            self.client.clone(),
            pager_sql,
            pager_params,
            items,
            next_token,
            seen_tokens,
            pages_fetched,
        ))
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let mut metadata = Metadata::with_dialect(self.dialect());
        metadata::populate_metadata(&mut metadata, &self.client).await?;
        Ok(Arc::new(metadata))
    }
}

fn value_ref_to_attribute_value(value: &ValueRef<'_>) -> Result<AttributeValue> {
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
        ValueRef::F32(v) => {
            if !v.is_finite() {
                return Err(Error::conversion(format!(
                    "DynamoDB does not support non-finite float value: {v}"
                )));
            }
            AttributeValue::N(v.to_string())
        }
        ValueRef::F64(v) => {
            if !v.is_finite() {
                return Err(Error::conversion(format!(
                    "DynamoDB does not support non-finite float value: {v}"
                )));
            }
            AttributeValue::N(v.to_string())
        }
        ValueRef::Str(v) | ValueRef::Json(v) => AttributeValue::S((*v).to_string()),
        ValueRef::Bytes(v) => {
            AttributeValue::B(aws_sdk_dynamodb::primitives::Blob::new((*v).to_vec()))
        }
        ValueRef::Decimal(v) => AttributeValue::N(v.to_string()),
        ValueRef::Array(items) => {
            let mut list = Vec::with_capacity(items.len());
            for item in *items {
                list.push(value_ref_to_attribute_value(&item.as_ref())?);
            }
            AttributeValue::L(list)
        }
        ValueRef::Map(entries) => {
            let mut map = HashMap::with_capacity(entries.len());
            for (k, v) in *entries {
                map.insert(k.to_string(), value_ref_to_attribute_value(&v.as_ref())?);
            }
            AttributeValue::M(map)
        }
        _ => AttributeValue::S(value.to_string()),
    };
    Ok(attr)
}

fn to_dynamodb_params(values: &[ValueRef<'_>]) -> Result<Vec<AttributeValue>> {
    values.iter().map(value_ref_to_attribute_value).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::{
        Driver as DynDriver, QueryResult, QueryResultExt, RowExt, TypedConnectionExt, Value,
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
        assert!(Driver::credentials(&url_no_auth, &empty_params)?.is_none());
        assert!(Driver::region(&empty_params)?.is_none());
        assert_eq!(
            Driver::endpoint_url(&url_no_auth, &empty_params)?,
            Some("https://localhost:8000".to_string())
        );

        let url_user_only = Url::parse("dynamodb://user@localhost")?;
        assert!(Driver::credentials(&url_user_only, &empty_params).is_err());
        assert_eq!(
            Driver::endpoint_url(&url_user_only, &empty_params)?,
            Some("https://localhost:443".to_string())
        );

        let url_http_default_port = Url::parse("dynamodb://localhost?scheme=http")?;
        let http_params: HashMap<String, String> =
            url_http_default_port.query_pairs().into_owned().collect();
        assert_eq!(
            Driver::endpoint_url(&url_http_default_port, &http_params)?,
            Some("http://localhost:80".to_string())
        );

        let url_with_auth = Url::parse(
            "dynamodb://ak%2F1:sk%2F%2B%3D@localhost:8000?region=us-west-2&scheme=http&session_token=tok",
        )?;
        let params: HashMap<String, String> = url_with_auth.query_pairs().into_owned().collect();
        let creds = Driver::credentials(&url_with_auth, &params)?
            .ok_or_else(|| Error::io("expected credentials".to_string()))?;
        assert_eq!(creds.access_key_id(), "ak/1");
        assert_eq!(creds.secret_access_key(), "sk/+=");
        assert_eq!(creds.session_token(), Some("tok"));
        assert_eq!(
            Driver::region(&params)?.map(|r| r.as_ref().to_string()),
            Some("us-west-2".to_string())
        );
        assert_eq!(
            Driver::endpoint_url(&url_with_auth, &params)?,
            Some("http://localhost:8000".to_string())
        );

        let url_no_host = Url::parse("dynamodb:///path?scheme=http")?;
        assert!(Driver::endpoint_url(&url_no_host, &params)?.is_none());

        let mut bad_scheme = HashMap::new();
        bad_scheme.insert("scheme".to_string(), "http://evil.com#".to_string());
        assert!(Driver::endpoint_url(&url_no_auth, &bad_scheme).is_err());
        Ok(())
    }

    #[test]
    fn test_to_dynamodb_params_all_variants() {
        let bytes = [0x01u8, 0x02];
        let arr_items = [Value::I32(1)];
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
            ValueRef::Array(&arr_items),
        ];
        let attrs = to_dynamodb_params(&values).expect("params");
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
        assert_eq!(
            attrs[18],
            AttributeValue::L(vec![AttributeValue::N("1".to_string())])
        );
        assert!(to_dynamodb_params(&[ValueRef::F64(f64::NAN)]).is_err());
        assert!(to_dynamodb_params(&[ValueRef::F32(f32::INFINITY)]).is_err());
    }

    #[tokio::test]
    async fn test_connect_errors_and_default_config() -> Result<()> {
        assert!(TypedDriver::connect(&Driver, "://invalid").await.is_err());
        assert!(
            TypedDriver::connect(&Driver, "dynamodb:///no-host?scheme=http")
                .await
                .is_err()
        );
        // Non-loopback cleartext HTTP without explicit credentials must be refused (MEDIUM-7)
        assert!(
            TypedDriver::connect(&Driver, "dynamodb://example.com:8000?scheme=http")
                .await
                .is_err()
        );
        // Invalid scan_schema_pages values rejected
        assert!(
            TypedDriver::connect(&Driver, "dynamodb://localhost?scan_schema_pages=0")
                .await
                .is_err()
        );
        assert!(
            TypedDriver::connect(&Driver, "dynamodb://localhost?scan_schema_pages=101")
                .await
                .is_err()
        );
        // Invalid, duplicate, or credential-less use_ambient_credentials=false rejected
        for bad_url in [
            "dynamodb://localhost?use_ambient_credentials=maybe",
            "dynamodb://localhost?use_ambient_credentials=",
            "dynamodb://localhost?use_ambient_credentials=true&use_ambient_credentials=false",
            "dynamodb://localhost?use_ambient_credentials=1&use_ambient_credentials=1",
            "dynamodb://localhost?use_ambient_credentials=false",
            "dynamodb://localhost?use_ambient_credentials=0",
            "dynamodb:///default?region=us-east-1&use_ambient_credentials=false",
            "dynamodb://dynamodb.us-east-1.amazonaws.com?region=us-east-1&use_ambient_credentials=false",
            "dynamodb://example.com:8000?scheme=http&use_ambient_credentials=1",
            "dynamodb://example.com:8000?scheme=http&use_ambient_credentials=true",
        ] {
            assert!(
                TypedDriver::connect(&Driver, bad_url).await.is_err(),
                "expected error for {bad_url}"
            );
        }
        // Numeric 1 opts in for HTTPS custom endpoint; explicit credentials work with false/0
        for ok_url in [
            "dynamodb://example.com:8000?region=us-east-1&use_ambient_credentials=1",
            "dynamodb://ak:sk@localhost:8000?region=us-east-1&scheme=http&use_ambient_credentials=false",
            "dynamodb://ak:sk@localhost:8000?region=us-east-1&scheme=http&use_ambient_credentials=0",
        ] {
            assert!(
                TypedDriver::connect(&Driver, ok_url).await.is_ok(),
                "expected ok for {ok_url}"
            );
        }
        let conn = TypedDriver::connect(&Driver, "dynamodb://localhost").await?;
        assert_eq!(conn.url(), "dynamodb://localhost");
        assert!(format!("{conn:?}").contains("Connection"));
        Ok(())
    }

    #[test]
    fn test_use_ambient_credentials_parsing() -> Result<()> {
        assert_eq!(
            Driver::use_ambient_credentials(&Url::parse("dynamodb://localhost")?)?,
            None
        );
        for truthy in ["true", "TRUE", "1"] {
            let url = Url::parse(&format!(
                "dynamodb://localhost?use_ambient_credentials={truthy}"
            ))?;
            assert_eq!(Driver::use_ambient_credentials(&url)?, Some(true));
        }
        for falsy in ["false", "FALSE", "0"] {
            let url = Url::parse(&format!(
                "dynamodb://localhost?use_ambient_credentials={falsy}"
            ))?;
            assert_eq!(Driver::use_ambient_credentials(&url)?, Some(false));
        }
        for invalid in [
            "dynamodb://localhost?use_ambient_credentials=maybe",
            "dynamodb://localhost?use_ambient_credentials=",
            "dynamodb://localhost?use_ambient_credentials=true&use_ambient_credentials=false",
            "dynamodb://localhost?use_ambient_credentials=0&use_ambient_credentials=1",
        ] {
            assert!(
                Driver::use_ambient_credentials(&Url::parse(invalid)?).is_err(),
                "expected error for {invalid}"
            );
        }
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
        assert_eq!(conn.execute("EXEC_PAGED WHERE k = ?", ("v",)).await?, 2);
        assert!(conn.execute("FAIL_SQL", ()).await.is_err());

        let mut res = conn.query("QUERY_SKIP WHERE k = ?", (1i32,)).await?;
        let r1 = res.next().await?.expect("expected row 1");
        assert_eq!(r1.get::<i128>(0)?, 10);
        let r2 = res.next().await?.expect("expected row 2");
        assert_eq!(r2.get::<i128>(0)?, 20);
        assert!(res.next().await?.is_none());
        drop(res);

        let mut empty_res = conn.query("QUERY_EMPTY", ()).await?;
        assert!(empty_res.schema().is_empty());
        assert!(empty_res.next().await?.is_none());
        drop(empty_res);
        assert!(conn.query("FAIL_SQL", ()).await.is_err());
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
            .expect("missing schema");
        let users = schema.get("users").expect("missing users table");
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

    #[test]
    fn affected_rows_reject_overflow() {
        assert!(add_item_count(u64::MAX, 1).is_err());
    }

    #[tokio::test]
    async fn test_metadata_paginates_list_tables_and_debug_redacts_secrets() -> Result<()> {
        let mock = MockServer::start().await;
        let addr = mock.address();

        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ListTables"))
            .and(body_string_contains("ExclusiveStartTableName"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(r#"{"TableNames":["orders"]}"#, "application/x-amz-json-1.0"),
            )
            .mount(&mock)
            .await;
        Mock::given(method("POST"))
            .and(header("x-amz-target", "DynamoDB_20120810.ListTables"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"TableNames":["users"],"LastEvaluatedTableName":"users"}"#,
                "application/x-amz-json-1.0",
            ))
            .mount(&mock)
            .await;
        for table in ["users", "orders"] {
            Mock::given(method("POST"))
                .and(header("x-amz-target", "DynamoDB_20120810.DescribeTable"))
                .and(body_string_contains(table))
                .respond_with(ResponseTemplate::new(200).set_body_raw(
                    format!(
                        r#"{{"Table":{{"TableName":"{table}","AttributeDefinitions":[{{"AttributeName":"id","AttributeType":"N"}}],"KeySchema":[{{"AttributeName":"id","KeyType":"HASH"}}]}}}}"#
                    ),
                    "application/x-amz-json-1.0",
                ))
                .mount(&mock)
                .await;
        }

        let url = format!(
            "dynamodb://my_ak:super_secret_sk@{}:{}?region=us-east-1&scheme=http&session_token=secret_tok",
            addr.ip(),
            addr.port()
        );
        let mut conn = TypedDriver::connect(&Driver, &url).await?;
        let debug_str = format!("{conn:?}");
        assert!(!debug_str.contains("super_secret_sk"));
        assert!(!debug_str.contains("secret_tok"));

        let metadata = conn.metadata().await?;
        let schema = metadata
            .current_catalog()
            .and_then(|c| c.current_schema())
            .expect("missing schema");
        assert!(schema.get("users").is_some());
        assert!(schema.get("orders").is_some());
        Ok(())
    }
}
