use crate::SnowflakeError;
use crate::results::{ColumnDefinition, PartitionFetcher, SnowflakeQueryResult, take_data_rows};
use base64::{Engine, engine::general_purpose::STANDARD};
use file_type::FileType;
use jiff::civil::DateTime;
use jiff::tz::Offset;
use jiff::{Timestamp, ToSpan};
use jwt_simple::prelude::{Claims, Duration, RS256KeyPair, RS256PublicKey, RSAKeyPairLike};
use reqwest::header::HeaderMap;
use rsql_driver::Error::{InvalidUrl, IoError};
use rsql_driver::{
    ColumnInfo, Metadata, Result, ResultSchema, TypedConnection, TypedDriver, ValueRef,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlparser::dialect::{Dialect, SnowflakeDialect};
use std::collections::HashMap;
use std::fmt::Write;
use std::future::{Future, ready};
use std::sync::Arc;
use url::Url;

const DATE_FORMATS: (&str, &str) = ("YYYY-MM-DD", "%Y-%m-%d");
const TIME_FORMATS: (&str, &str) = ("HH24:MI:SS.FF", "%H:%M:%S.%f");
const DATETIME_NO_TZ_FORMATS: (&str, &str) = ("YYYY-MM-DDTHH24:MI:SS.FF", "%Y-%m-%dT%H:%M:%S.%f");
const DATETIME_TZ_FORMATS: (&str, &str) =
    ("YYYY-MM-DDTHH24:MI:SS.FFTZHTZM", "%Y-%m-%dT%H:%M:%S.%f%:z");

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = SnowflakeConnection;

    fn identifier(&self) -> &'static str {
        "snowflake"
    }

    fn connect(&self, url: &str) -> impl Future<Output = Result<Self::Connection>> + Send {
        let result = Url::parse(url)
            .map_err(|error| InvalidUrl(error.to_string()))
            .and_then(|parsed_url| {
                let password = parsed_url.password().map(ToString::to_string);
                SnowflakeConnection::new(url, password)
            });
        ready(result)
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

#[derive(Debug)]
pub struct SnowflakeConnection {
    url: String,
    base_url: String,
    issuer: Option<String>,
    subject: Option<String>,
    key_pair: Option<RS256KeyPair>,
    jwt_expires_at: Option<DateTime>,
    client: reqwest::Client,
}

impl SnowflakeConnection {
    /// Establish a new connection to Snowflake.
    ///
    /// # Errors
    /// Errors if the URL is malformed, the account, user, private key, or public key are missing,
    /// or if the private key or public key files are missing or malformed.
    pub(crate) fn new(url: &str, password: Option<String>) -> Result<Self> {
        let parsed_url = Url::parse(url)?;
        let query_params: HashMap<String, String> = parsed_url.query_pairs().into_owned().collect();
        let base_url = parsed_url
            .host_str()
            .ok_or(SnowflakeError::MissingAccount)
            .map_err(|error| IoError(error.to_string()))?
            .to_string();
        let account = base_url
            .split('.')
            .next()
            .ok_or(SnowflakeError::MissingAccount)
            .map_err(|error| IoError(error.to_string()))?;
        let user = parsed_url.username();
        let base_url = format!("https://{base_url}/api/v2/statements");

        if let Some(password) = password {
            let client = Self::new_client_oauth(&password)?;
            Ok(Self {
                url: url.to_string(),
                base_url,
                issuer: None,
                subject: None,
                key_pair: None,
                jwt_expires_at: None,
                client,
            })
        } else {
            let private_key_file = query_params
                .get("private_key_file")
                .ok_or(SnowflakeError::MissingPrivateKey)
                .map_err(|error| IoError(error.to_string()))?
                .clone();
            let public_key_file = query_params
                .get("public_key_file")
                .ok_or(SnowflakeError::MissingPublicKey)
                .map_err(|error| IoError(error.to_string()))?
                .clone();

            #[expect(
                clippy::map_err_ignore,
                reason = "SnowflakeError maps key loading failures to unit variants"
            )]
            let private_key = std::fs::read_to_string(private_key_file)
                .map_err(|_| SnowflakeError::MissingPrivateKey)
                .map_err(|error| IoError(error.to_string()))?;
            #[expect(
                clippy::map_err_ignore,
                reason = "SnowflakeError maps key loading failures to unit variants"
            )]
            let public_key = std::fs::read_to_string(public_key_file)
                .map_err(|_| SnowflakeError::MissingPublicKey)
                .map_err(|error| IoError(error.to_string()))?;
            #[expect(
                clippy::map_err_ignore,
                reason = "SnowflakeError maps key parsing failures to unit variants"
            )]
            let key_pair = RS256KeyPair::from_pem(&private_key)
                .map_err(|_| SnowflakeError::MissingPrivateKey)
                .map_err(|error| IoError(error.to_string()))?;

            let (issuer, subject) = get_issuer_and_subject(&public_key, account, user)?;
            let jwt_expires_at = Offset::UTC
                .to_datetime(Timestamp::now())
                .checked_add(1.hour())?;

            let client = Self::new_client_keypair(&issuer, &subject, &key_pair)?;
            Ok(Self {
                url: url.to_string(),
                base_url,
                issuer: Some(issuer),
                subject: Some(subject),
                key_pair: Some(key_pair),
                jwt_expires_at: Some(jwt_expires_at),
                client,
            })
        }
    }

    /// Create a new client.
    ///
    /// # Errors
    /// Errors if there is an issue building the underlying client.
    fn new_client(auth_token: &str, token_type: &str) -> Result<reqwest::Client> {
        let mut headers = HashMap::new();
        headers.insert("Authorization".to_owned(), format!("Bearer {auth_token}"));
        headers.insert("Content-Type".to_owned(), "application/json".to_owned());
        headers.insert(
            "X-Snowflake-Authorization-Token-Type".to_owned(),
            token_type.to_owned(),
        );
        #[expect(
            clippy::map_err_ignore,
            reason = "SnowflakeError maps header conversion failures to a unit variant"
        )]
        let header_map: HeaderMap = (&headers)
            .try_into()
            .map_err(|_| SnowflakeError::MalformedHeaders)
            .map_err(|error| IoError(error.to_string()))?;

        let version = env!("CARGO_PKG_VERSION");
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        let user_agent = format!("rsql/{version} ({os}; {arch})");

        #[expect(
            clippy::map_err_ignore,
            reason = "SnowflakeError maps HTTP client build failures to a unit variant"
        )]
        reqwest::ClientBuilder::new()
            .user_agent(user_agent)
            .default_headers(header_map)
            .build()
            .map_err(|_| SnowflakeError::ClientCreation)
            .map_err(|error| IoError(error.to_string()))
    }

    /// Create a new client using an OAuth token.
    ///
    /// # Errors
    /// Errors if there is an issue building client headers.
    fn new_client_oauth(oauth_token: &str) -> Result<reqwest::Client> {
        Self::new_client(oauth_token, "OAUTH")
    }

    /// Create a new client using a keypair.
    ///
    /// # Errors
    /// Errors if there is an issue signing the JWT.
    fn new_client_keypair(
        issuer: &str,
        subject: &str,
        key_pair: &RS256KeyPair,
    ) -> Result<reqwest::Client> {
        let claims = Claims::create(Duration::from_hours(1))
            .with_issuer(issuer)
            .with_subject(subject);

        #[expect(
            clippy::map_err_ignore,
            reason = "SnowflakeError maps JWT signing failures to a unit variant"
        )]
        let token = key_pair
            .sign(claims)
            .map_err(|_| SnowflakeError::JwtSignature)
            .map_err(|error| IoError(error.to_string()))?;

        Self::new_client(&token, "KEYPAIR_JWT")
    }

    /// If this connection is configured to use a key pair, check if the JWT has expired and refresh
    /// it if necessary, advancing `jwt_expires_at` by one hour.
    ///
    /// # Errors
    /// Errors if creating a new client with the key pair fails.
    fn check_jwt_refresh(&mut self) -> Result<()> {
        if let (Some(jwt_expires_at), Some(issuer), Some(subject), Some(key_pair)) = (
            self.jwt_expires_at,
            &self.issuer,
            &self.subject,
            &self.key_pair,
        ) {
            let now = Offset::UTC.to_datetime(Timestamp::now());
            if jwt_expires_at < now {
                self.client = Self::new_client_keypair(issuer, subject, key_pair)?;
                self.jwt_expires_at = Some(now.checked_add(1.hour())?);
            }
        }
        Ok(())
    }

    /// Execute a SQL query against the Snowflake API.
    ///
    /// # Errors
    /// Errors if the request fails to receive a response.
    async fn request_with_bindings(
        &mut self,
        sql: &str,
        bindings: Option<serde_json::Value>,
    ) -> Result<reqwest::Response> {
        self.check_jwt_refresh()?;
        let mut body = json!({
            "statement": sql,
            "timeout": 10,
            "parameters": {
                "DATE_OUTPUT_FORMAT": DATE_FORMATS.0,
                "TIME_OUTPUT_FORMAT": TIME_FORMATS.0,
                "TIMESTAMP_LTZ_OUTPUT_FORMAT": DATETIME_NO_TZ_FORMATS.0,
                "TIMESTAMP_NTZ_OUTPUT_FORMAT": DATETIME_NO_TZ_FORMATS.0,
                "TIMESTAMP_OUTPUT_FORMAT": DATETIME_NO_TZ_FORMATS.0,
                "TIMESTAMP_TZ_OUTPUT_FORMAT": DATETIME_TZ_FORMATS.0,
            }
        });
        if let Some(bindings) = bindings {
            body.as_object_mut()
                .ok_or_else(|| IoError("Snowflake request body is not a JSON object".to_string()))?
                .insert("bindings".to_string(), bindings);
        }
        self.client
            .post(&self.base_url)
            .body(body.to_string())
            .send()
            .await
            .map_err(SnowflakeError::Request)
            .map_err(|error| IoError(error.to_string()))
    }

    #[cfg(test)]
    fn set_base_url(&mut self, base_url: &str) {
        self.base_url = format!("{base_url}/api/v2/statements");
    }
}

/// Generate a fingerprint for a public key
/// Doing this manually since `jwt_simple` uses url-safe base64 when standard is required.
///
/// # Errors
/// Errors if the public key is malformed.
fn public_key_fingerprint(public_key: &str) -> Result<String> {
    #[expect(
        clippy::map_err_ignore,
        reason = "SnowflakeError maps public key parsing failures to a unit variant"
    )]
    let public_key = RS256PublicKey::from_pem(public_key)
        .map_err(|_| SnowflakeError::MalformedPublicKey)
        .map_err(|error| IoError(error.to_string()))?;
    #[expect(
        clippy::map_err_ignore,
        reason = "SnowflakeError maps public key encoding failures to a unit variant"
    )]
    let pub_key_der = public_key
        .to_der()
        .map_err(|_| SnowflakeError::MalformedPublicKey)
        .map_err(|error| IoError(error.to_string()))?;
    let mut hasher = Sha256::new();
    hasher.update(&pub_key_der);
    Ok(STANDARD.encode(hasher.finalize()))
}

/// Get issuer and subject for a public key
/// Snowflake requires the issuer and subject to be constructed with the account, user, and fingerprint.
///
/// # Errors
/// Errors if the public key is malformed.
fn get_issuer_and_subject(public_key: &str, account: &str, user: &str) -> Result<(String, String)> {
    let fingerprint = public_key_fingerprint(public_key)?;
    let issuer = format!("{account}.{user}.SHA256:{fingerprint}");
    let subject = format!("{account}.{user}");
    Ok((issuer, subject))
}

impl TypedConnection for SnowflakeConnection {
    type QueryResult<'c> = SnowflakeQueryResult;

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
        let bindings = to_snowflake_bindings(params);
        let response = self
            .request_with_bindings(sql, bindings)
            .await?
            .error_for_status()
            .map_err(SnowflakeError::Response)
            .map_err(|error| IoError(error.to_string()))?;
        let response_json: serde_json::Value = response
            .json()
            .await
            .map_err(SnowflakeError::Response)
            .map_err(|error| IoError(error.to_string()))?;
        let row_count = response_json
            .get("data")
            .and_then(serde_json::Value::as_array)
            .and_then(|rows| rows.first())
            .and_then(serde_json::Value::as_array)
            .and_then(|row| row.first())
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                SnowflakeError::ResponseContent("Query executed: row count not found".into())
            })
            .map_err(|error| IoError(error.to_string()))?
            .parse::<u64>()
            .map_err(|error| {
                SnowflakeError::ResponseContent(format!(
                    "Query executed: row count not a number: {error}"
                ))
            })
            .map_err(|error| IoError(error.to_string()))?;
        Ok(row_count)
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let bindings = to_snowflake_bindings(params);
        let response = self
            .request_with_bindings(sql, bindings)
            .await?
            .error_for_status()
            .map_err(SnowflakeError::Response)
            .map_err(|error| IoError(error.to_string()))?;
        let mut response_json: serde_json::Value = response
            .json()
            .await
            .map_err(|error| {
                SnowflakeError::ResponseContent(format!("Error parsing Response: {error}"))
            })
            .map_err(|error| IoError(error.to_string()))?;

        let handle = response_json
            .get("statementHandle")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| SnowflakeError::ResponseContent("No handle in Response".into()))
            .map_err(|error| IoError(error.to_string()))?
            .to_string();
        let result_set_metadata = response_json
            .get("resultSetMetaData")
            .ok_or_else(|| {
                SnowflakeError::ResponseContent("No result-set metadata in response".into())
            })
            .map_err(|error| IoError(error.to_string()))?;
        let partition_count = result_set_metadata
            .get("partitionInfo")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| SnowflakeError::ResponseContent("No partition data in response".into()))
            .map_err(|error| IoError(error.to_string()))?
            .len();
        let column_definitions: Vec<_> = result_set_metadata
            .get("rowType")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| {
                SnowflakeError::ResponseContent("No ResultSet row type info in response".into())
            })
            .map_err(|error| IoError(error.to_string()))?
            .iter()
            .map(ColumnDefinition::try_from_value)
            .collect::<Result<Vec<_>>>()?;

        let schema = ResultSchema::new(
            column_definitions
                .iter()
                .map(|col| {
                    ColumnInfo::with_type(col.name(), col.data_type(), col.native_type(), None)
                })
                .collect(),
        );

        let initial_rows = take_data_rows(&mut response_json)?;
        let fetcher = (partition_count > 1).then(|| {
            PartitionFetcher::new(
                self.client.clone(),
                self.base_url.clone(),
                handle,
                partition_count,
            )
        });

        Ok(SnowflakeQueryResult::new(
            schema,
            column_definitions,
            initial_rows,
            fetcher,
        ))
    }

    fn metadata(&mut self) -> impl Future<Output = Result<Arc<Metadata>>> + Send {
        ready(Ok(Arc::new(Metadata::with_dialect(self.dialect()))))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(SnowflakeDialect {})
    }
}

fn to_snowflake_bindings(values: &[ValueRef<'_>]) -> Option<serde_json::Value> {
    if values.is_empty() {
        return None;
    }
    let mut bindings = serde_json::Map::with_capacity(values.len());
    for (i, value) in values.iter().enumerate() {
        let (sf_type, sf_value) = match value {
            ValueRef::Null => ("TEXT", serde_json::Value::Null),
            ValueRef::Bool(v) => ("BOOLEAN", json!(v.to_string())),
            ValueRef::I8(v) => ("FIXED", json!(v.to_string())),
            ValueRef::I16(v) => ("FIXED", json!(v.to_string())),
            ValueRef::I32(v) => ("FIXED", json!(v.to_string())),
            ValueRef::I64(v) => ("FIXED", json!(v.to_string())),
            ValueRef::I128(v) => ("FIXED", json!(v.to_string())),
            ValueRef::U8(v) => ("FIXED", json!(v.to_string())),
            ValueRef::U16(v) => ("FIXED", json!(v.to_string())),
            ValueRef::U32(v) => ("FIXED", json!(v.to_string())),
            ValueRef::U64(v) => ("FIXED", json!(v.to_string())),
            ValueRef::U128(v) => ("FIXED", json!(v.to_string())),
            ValueRef::F32(v) => ("REAL", json!(v.to_string())),
            ValueRef::F64(v) => ("REAL", json!(v.to_string())),
            ValueRef::Str(v) => ("TEXT", serde_json::Value::String((*v).to_string())),
            ValueRef::Bytes(v) => {
                let mut hex_str = String::with_capacity(v.len() * 2);
                for byte in *v {
                    write!(&mut hex_str, "{byte:02x}").unwrap_or_default();
                }
                ("BINARY", serde_json::Value::String(hex_str))
            }
            ValueRef::Decimal(v) => ("FIXED", json!(v.to_string())),
            ValueRef::Date(v) => ("DATE", json!(v.to_string())),
            ValueRef::Time(v) => ("TIME", json!(v.to_string())),
            ValueRef::DateTime(v) => ("TIMESTAMP_NTZ", json!(v.to_string())),
            _ => ("TEXT", json!(value.to_string())),
        };
        let binding = json!({"type": sf_type, "value": sf_value});
        bindings.insert((i + 1).to_string(), binding);
    }
    Some(serde_json::Value::Object(bindings))
}

#[cfg(test)]
mod test {
    use super::*;
    use jiff::civil;
    use jiff::civil::{Date, Time};
    use rsql_driver::{QueryResultExt, Row, TypedConnectionExt, Value};
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[expect(
        clippy::too_many_lines,
        reason = "mock Snowflake API response JSON fixture"
    )]
    fn initial_response_json() -> serde_json::Value {
        json!({
            "resultSetMetaData": {
                "numRows": 2,
                "format": "jsonv2",
                "partitionInfo": [
                    {
                        "rowCount": 1,
                        "uncompressedSize": 133
                    },
                    {
                        "rowCount": 1,
                        "uncompressedSize": 133
                    }
                ],
                "rowType": [
                    {
                        "name": "Int",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": false,
                        "type": "fixed",
                        "byteLength": null,
                        "length": null,
                        "scale": 0,
                        "precision": 1,
                        "collation": null
                    },
                    {
                        "name": "Float",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": false,
                        "type": "fixed",
                        "byteLength": null,
                        "length": null,
                        "scale": 1,
                        "precision": 2,
                        "collation": null
                    },
                    {
                        "name": "Boolean",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": true,
                        "type": "boolean",
                        "byteLength": null,
                        "length": null,
                        "scale": null,
                        "precision": null,
                        "collation": null
                    },
                    {
                        "name": "Time",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": true,
                        "type": "time",
                        "byteLength": null,
                        "length": null,
                        "scale": 9,
                        "precision": 0,
                        "collation": null
                    },
                    {
                        "name": "Date",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": true,
                        "type": "date",
                        "byteLength": null,
                        "length": null,
                        "scale": null,
                        "precision": null,
                        "collation": null
                    },
                    {
                        "name": "DateTimeNTZ",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": true,
                        "type": "timestamp_ntz",
                        "byteLength": null,
                        "length": null,
                        "scale": 9,
                        "precision": 0,
                        "collation": null
                    },
                    {
                        "name": "DateTimeTZ",
                        "database": "",
                        "schema": "",
                        "table": "",
                        "nullable": true,
                        "type": "timestamp_tz",
                        "byteLength": null,
                        "length": null,
                        "scale": 9,
                        "precision": 0,
                        "collation": null
                    }
                ]
            },
            "data": [
                [
                    "1",
                    "2.1",
                    "false",
                    "19:57:48.000000000",
                    "2024-08-14",
                    "2024-08-14T19:57:48.000000000",
                    "2024-08-14T19:57:48.000000000-0700"
                ],
            ],
            "code": "090001",
            "statementStatusUrl": "/api/v2/statements/01b69c52-0002-cff6-007b-7807000435b2?requestId=d6b5ab52-ffdb-41ec-84f1-33709b075eaf",
            "requestId": "d6b5ab52-ffdb-41ec-84f1-33709b075eaf",
            "sqlState": "00000",
            "statementHandle": "01b69c52-0002-cff6-007b-7807000435b2",
            "message": "Statement executed successfully.",
            "createdOn": 123_456
        })
    }

    fn partition_handle_response_json() -> serde_json::Value {
        json!({
            "data": [
                [
                    "2",
                    "3.1",
                    "true",
                    "23:59:59.123456789",
                    "2000-01-01",
                    "2000-01-01T23:59:59.123456789",
                    "2000-01-01T23:59:59.123456789-0000"
                ]
            ]
        })
    }

    #[tokio::test]
    async fn test_query_against_mock() -> Result<()> {
        let mock = MockServer::start().await;
        let response_json = initial_response_json();
        let handle = "01b69c52-0002-cff6-007b-7807000435b2";
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(response_json))
            .mount(&mock)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/api/v2/statements/{handle}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(partition_handle_response_json()),
            )
            .expect(1)
            .mount(&mock)
            .await;

        let database_url = "snowflake://abc123.snowflakecomputing.com/?user=test".to_string();
        let mut connection =
            SnowflakeConnection::new(&database_url, Some("auth_token".to_string()))?;
        assert_eq!(database_url, connection.url());
        connection.set_base_url(&mock.uri());

        let bytes = vec![0x00u8, 0xab, 0xff];
        let mut result = connection
            .query(
                "SELECT Int, Float, Boolean, Time, Date, DateTimeNTZ, DateTimeTZ, FROM table LIMIT 2", &[&bytes]
            )
            .await?;
        let row1 = result.next().await?.map(Row::to_owned_values).transpose()?;
        assert_eq!(
            row1,
            Some(vec![
                Value::I64(1),
                Value::F64(2.1),
                Value::Bool(false),
                Value::Time(Time::new(19, 57, 48, 0)?),
                Value::Date(Date::new(2024, 8, 14)?),
                Value::DateTime(DateTime::from_parts(
                    Date::new(2024, 8, 14)?,
                    Time::new(19, 57, 48, 0)?,
                )),
                Value::DateTime(DateTime::from_parts(
                    Date::new(2024, 8, 14)?,
                    Time::new(19, 57, 48, 0)?,
                )),
            ])
        );
        let row2 = result.next().await?.map(Row::to_owned_values).transpose()?;
        assert_eq!(
            row2,
            Some(vec![
                Value::I64(2),
                Value::F64(3.1),
                Value::Bool(true),
                Value::Time(Time::new(23, 59, 59, 123_456_789)?),
                Value::Date(Date::new(2000, 1, 1)?),
                Value::DateTime(DateTime::from_parts(
                    Date::new(2000, 1, 1)?,
                    Time::new(23, 59, 59, 123_456_789)?
                )),
                Value::DateTime(DateTime::from_parts(
                    Date::new(2000, 1, 1)?,
                    Time::new(23, 59, 59, 123_456_789)?
                )),
            ])
        );
        assert!(result.next().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn test_lazy_partition_not_fetched_until_needed() -> Result<()> {
        let mock = MockServer::start().await;
        let handle = "01b69c52-0002-cff6-007b-7807000435b2";
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(initial_response_json()))
            .mount(&mock)
            .await;

        Mock::given(method("GET"))
            .and(path(format!("/api/v2/statements/{handle}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(partition_handle_response_json()),
            )
            .expect(0)
            .mount(&mock)
            .await;

        let database_url = "snowflake://abc123.snowflakecomputing.com/?user=test";
        let mut connection =
            SnowflakeConnection::new(database_url, Some("auth_token".to_string()))?;
        connection.set_base_url(&mock.uri());

        let mut result = connection.query("SELECT * FROM table", &[]).await?;
        let row1 = result.next().await?;
        assert!(row1.is_some());
        drop(result);
        Ok(())
    }

    #[test]
    fn test_jwt_refresh_updates_expiry() {
        let keypair = RS256KeyPair::generate(2048).expect("generate keypair");
        let public_cert = keypair.public_key().to_pem().expect("export public pem");
        let (issuer, subject) =
            get_issuer_and_subject(&public_cert, "abc123", "test").expect("issuer and subject");
        let client = SnowflakeConnection::new_client_keypair(&issuer, &subject, &keypair)
            .expect("keypair client");
        let expired = Offset::UTC
            .to_datetime(Timestamp::now())
            .checked_sub(10.minutes())
            .expect("expired timestamp");

        let mut connection = SnowflakeConnection {
            url: "snowflake://abc123.snowflakecomputing.com/?user=test".to_string(),
            base_url: "https://abc123.snowflakecomputing.com/api/v2/statements".to_string(),
            issuer: Some(issuer),
            subject: Some(subject),
            key_pair: Some(keypair),
            jwt_expires_at: Some(expired),
            client,
        };

        connection.check_jwt_refresh().expect("refresh jwt");
        let refreshed = connection.jwt_expires_at.expect("updated expiry");
        let now = Offset::UTC.to_datetime(Timestamp::now());
        assert!(refreshed > now);
    }

    #[tokio::test]
    async fn test_execute_against_mock() -> Result<()> {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [["3"]]})))
            .mount(&mock)
            .await;

        let database_url = "snowflake://abc123.snowflakecomputing.com/?user=test";
        let mut connection =
            SnowflakeConnection::new(database_url, Some("auth_token".to_string()))?;
        connection.set_base_url(&mock.uri());

        assert_eq!(connection.execute("DELETE FROM table", &[]).await?, 3);
        Ok(())
    }

    #[tokio::test]
    async fn test_query_missing_metadata() -> Result<()> {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statementHandle": "handle",
                "data": []
            })))
            .mount(&mock)
            .await;

        let database_url = "snowflake://abc123.snowflakecomputing.com/?user=test";
        let mut connection =
            SnowflakeConnection::new(database_url, Some("auth_token".to_string()))?;
        connection.set_base_url(&mock.uri());

        assert!(connection.query("SELECT 1", &[]).await.is_err());
        Ok(())
    }

    #[test]
    fn test_private_key_paths_are_parsed_before_loading() {
        let result = SnowflakeConnection::new(
            "snowflake://abc123.snowflakecomputing.com/?user=test&private_key_file=missing-private.pem&public_key_file=missing-public.pem",
            None,
        );
        assert!(result.is_err());
    }

    #[test]
    fn test_get_issuer_and_subject() {
        let keypair = RS256KeyPair::generate(2048).expect("cannot generate key for tests");
        let public_cert = keypair
            .public_key()
            .to_pem()
            .expect("cannot generate cert for tests");
        let expected_thumbprint =
            public_key_fingerprint(&public_cert).expect("cannot generate thumbprint");
        let (issuer, subject) = get_issuer_and_subject(&public_cert, "abc123", "test")
            .expect("Failed to get issuer and subject");
        assert_eq!(subject, "abc123.test");
        assert_eq!(issuer, format!("abc123.test.SHA256:{expected_thumbprint}"));
    }

    #[test]
    fn test_column_maps_null() {
        let column = ColumnDefinition::new("column".to_string(), "fixed".to_string(), None);
        assert_eq!(
            column.convert_to_value(&json!(null)).ok(),
            Some(Value::Null)
        );
    }

    #[test]
    fn test_float_column() {
        let column = ColumnDefinition::new("float".to_string(), "fixed".to_string(), Some(5));
        assert_eq!(
            column
                .convert_to_value(&json!("1.23456"))
                .expect("failed to convert to value"),
            Value::F64(1.23456)
        );
        assert_eq!(
            column
                .convert_to_value(&json!("0.00001"))
                .expect("failed to convert to value"),
            Value::F64(0.00001)
        );
        assert_eq!(
            column
                .convert_to_value(&json!("-123.45678"))
                .expect("failed to convert to value"),
            Value::F64(-123.45678)
        );
        assert_eq!(
            column
                .convert_to_value(&json!("9999999.99999"))
                .expect("failed to convert to value"),
            Value::F64(9_999_999.999_99)
        );
        assert!(column.convert_to_value(&json!("not_a_number")).is_err());
        assert!(column.convert_to_value(&json!("1,23456")).is_err());
    }

    #[test]
    fn test_int_column() {
        let int_column = ColumnDefinition::new("int".to_string(), "fixed".to_string(), None);

        assert_eq!(
            int_column
                .convert_to_value(&json!("1"))
                .expect("failed to convert to _value"),
            Value::I64(1)
        );
        assert_eq!(
            int_column
                .convert_to_value(&json!("0"))
                .expect("failed to convert to _value"),
            Value::I64(0)
        );
        assert_eq!(
            int_column
                .convert_to_value(&json!("156516516514"))
                .expect("invalid value"),
            Value::I64(156_516_516_514)
        );
        assert_eq!(
            int_column
                .convert_to_value(&json!("-9999999"))
                .expect("failed to convert to value"),
            Value::I64(-9_999_999)
        );
        assert_eq!(
            int_column
                .convert_to_value(&json!(i64::MIN.to_string()))
                .expect("failed to convert to value"),
            Value::I64(i64::MIN)
        );
        assert_eq!(
            int_column
                .convert_to_value(&json!(i64::MAX.to_string()))
                .expect("failed to convert to value"),
            Value::I64(i64::MAX)
        );
        assert!(int_column.convert_to_value(&json!("1.3434")).is_err());
    }

    #[test]
    fn test_boolean_column() {
        let column = ColumnDefinition::new("bool".to_string(), "boolean".to_string(), None);
        assert_eq!(
            column
                .convert_to_value(&json!("true"))
                .expect("failed to convert to value"),
            Value::Bool(true)
        );
        assert_eq!(
            column
                .convert_to_value(&json!("false"))
                .expect("failed to convert to value"),
            Value::Bool(false)
        );
        assert!(column.convert_to_value(&json!("not_a_boolean")).is_err());
    }

    #[test]
    fn test_date_column() {
        let column = ColumnDefinition::new("date".to_string(), "date".to_string(), None);
        assert_eq!(
            column
                .convert_to_value(&json!("2024-08-24"))
                .expect("failed to convert to value"),
            Value::Date(civil::date(2024, 8, 24))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("1993-05-07"))
                .expect("failed to convert to value"),
            Value::Date(civil::date(1993, 5, 7))
        );
        assert!(column.convert_to_value(&json!("not_a_date")).is_err());
    }

    #[test]
    fn test_time_column() {
        let column = ColumnDefinition::new("time".to_string(), "time".to_string(), None);
        assert_eq!(
            column
                .convert_to_value(&json!("12:00:00.000000000"))
                .expect("failed to convert to value"),
            Value::Time(civil::time(12, 0, 0, 0))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("00:00:00.123456789"))
                .expect("failed to convert to value"),
            Value::Time(civil::time(0, 0, 0, 123_456_789))
        );
        assert!(column.convert_to_value(&json!("not_a_time")).is_err());
    }

    #[test]
    fn test_datetime_ntz_column() {
        let column = ColumnDefinition::new(
            "timestamp_ntz".to_string(),
            "timestamp_ntz".to_string(),
            None,
        );
        assert_eq!(
            column
                .convert_to_value(&json!("2025-01-01T23:59:59.000000000"))
                .expect("failed to convert to value"),
            Value::DateTime(DateTime::from_parts(
                civil::date(2025, 1, 1),
                civil::time(23, 59, 59, 0),
            ))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("2001-01-01T23:59:59.123456789"))
                .expect("failed to convert to value"),
            Value::DateTime(DateTime::from_parts(
                civil::date(2001, 1, 1),
                civil::time(23, 59, 59, 123_456_789),
            ))
        );
        assert!(column.convert_to_value(&json!("not_a_datetime")).is_err());
    }

    #[test]
    fn test_datetime_ltz_column() {
        let column = ColumnDefinition::new(
            "timestamp_ltz".to_string(),
            "timestamp_ltz".to_string(),
            None,
        );
        assert_eq!(
            column
                .convert_to_value(&json!("2025-01-01T23:59:59.000000000"))
                .expect("failed to convert to value"),
            Value::DateTime(DateTime::from_parts(
                civil::date(2025, 1, 1),
                civil::time(23, 59, 59, 0),
            ))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("2001-01-01T23:59:59.123456789"))
                .expect("failed to convert to value"),
            Value::DateTime(DateTime::from_parts(
                civil::date(2001, 1, 1),
                civil::time(23, 59, 59, 123_456_789),
            ))
        );
        assert!(column.convert_to_value(&json!("not_a_datetime")).is_err());
    }

    #[test]
    fn test_datetime_tz_column() {
        let column =
            ColumnDefinition::new("timestamp_tz".to_string(), "timestamp_tz".to_string(), None);
        assert_eq!(
            column
                .convert_to_value(&json!("2025-01-01T23:59:59.000000000-0700"))
                .expect("failed to convert to value"),
            Value::DateTime(DateTime::from_parts(
                civil::date(2025, 1, 1),
                civil::time(23, 59, 59, 0),
            ))
        );
        assert_eq!(
            column
                .convert_to_value(&json!("2001-01-01T23:59:59.123456789+0000"))
                .expect("failed to convert to value"),
            Value::DateTime(DateTime::from_parts(
                civil::date(2001, 1, 1),
                civil::time(23, 59, 59, 123_456_789),
            ))
        );
        assert!(column.convert_to_value(&json!("not_a_datetime")).is_err());
    }

    #[test]
    fn test_to_snowflake_bindings_empty() {
        let result = to_snowflake_bindings(&[]);
        assert!(result.is_none());
    }

    #[test]
    fn test_to_snowflake_bindings_with_values() {
        let bytes = [0x00u8, 0xab, 0xff];
        let values = [
            ValueRef::I32(42),
            ValueRef::Str("hello"),
            ValueRef::Null,
            ValueRef::F64(1.5),
            ValueRef::Bool(true),
            ValueRef::Bytes(&bytes),
        ];
        let result = to_snowflake_bindings(&values).expect("bindings object");
        assert_eq!(result["1"]["type"], "FIXED");
        assert_eq!(result["1"]["value"], "42");
        assert_eq!(result["2"]["type"], "TEXT");
        assert_eq!(result["2"]["value"], "hello");
        assert_eq!(result["3"]["type"], "TEXT");
        assert!(result["3"]["value"].is_null());
        assert_eq!(result["4"]["type"], "REAL");
        assert_eq!(result["4"]["value"], "1.5");
        assert_eq!(result["5"]["type"], "BOOLEAN");
        assert_eq!(result["5"]["value"], "true");
        assert_eq!(result["6"]["type"], "BINARY");
        assert_eq!(result["6"]["value"], "00abff");
    }

    #[test]
    fn test_to_snowflake_bindings_all_remaining_variants() {
        let arr_items = [Value::I32(1)].into();
        let values = [
            ValueRef::I8(-1),
            ValueRef::I16(-2),
            ValueRef::I64(-4),
            ValueRef::I128(-5),
            ValueRef::U8(1),
            ValueRef::U16(2),
            ValueRef::U32(3),
            ValueRef::U64(4),
            ValueRef::U128(5),
            ValueRef::F32(1.25),
            ValueRef::Decimal(rust_decimal::Decimal::new(123, 2)),
            ValueRef::Date(Date::constant(2024, 5, 6)),
            ValueRef::Time(Time::constant(12, 34, 56, 0)),
            ValueRef::DateTime(DateTime::constant(2024, 5, 6, 12, 34, 56, 0)),
            ValueRef::Array(rsql_driver::ArrayRef::Owned(arr_items)),
        ];
        let result = to_snowflake_bindings(&values).expect("bindings object");
        assert_eq!(result["1"]["type"], "FIXED");
        assert_eq!(result["2"]["type"], "FIXED");
        assert_eq!(result["3"]["type"], "FIXED");
        assert_eq!(result["4"]["type"], "FIXED");
        assert_eq!(result["5"]["type"], "FIXED");
        assert_eq!(result["6"]["type"], "FIXED");
        assert_eq!(result["7"]["type"], "FIXED");
        assert_eq!(result["8"]["type"], "FIXED");
        assert_eq!(result["9"]["type"], "FIXED");
        assert_eq!(result["10"]["type"], "REAL");
        assert_eq!(result["11"]["type"], "FIXED");
        assert_eq!(result["12"]["type"], "DATE");
        assert_eq!(result["13"]["type"], "TIME");
        assert_eq!(result["14"]["type"], "TIMESTAMP_NTZ");
        assert_eq!(result["15"]["type"], "TEXT");
    }

    #[tokio::test]
    async fn test_driver_trait_metadata_dialect_and_url_errors() -> Result<()> {
        use rsql_driver::Driver as DynDriver;

        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "snowflake");
        assert_eq!(DynDriver::identifier(&driver), "snowflake");
        assert!(format!("{driver:?}").contains("Driver"));

        let file_type = FileType::from_bytes(b"plain");
        assert!(!TypedDriver::supports_file_type(&driver, file_type));
        assert!(!DynDriver::supports_file_type(&driver, file_type));

        assert!(TypedDriver::connect(&driver, "://invalid").await.is_err());
        assert!(SnowflakeConnection::new("snowflake:///no-host", Some("tok".to_string())).is_err());
        assert!(
            SnowflakeConnection::new("snowflake://acct.snowflakecomputing.com/", None).is_err()
        );
        assert!(
            SnowflakeConnection::new(
                "snowflake://acct.snowflakecomputing.com/?private_key_file=missing.pem",
                None
            )
            .is_err()
        );
        // Malformed header (CR/LF in token)
        assert!(
            SnowflakeConnection::new(
                "snowflake://acct.snowflakecomputing.com/",
                Some("bad\r\ntoken".to_string())
            )
            .is_err()
        );
        // Malformed public key PEM
        assert!(public_key_fingerprint("not-a-valid-pem").is_err());

        let url = "snowflake://user:token@acct.snowflakecomputing.com/";
        let mut conn = TypedDriver::connect(&driver, url).await?;
        assert_eq!(conn.url(), url);
        assert!(conn.dialect().is::<SnowflakeDialect>());
        let metadata = conn.metadata().await?;
        assert_eq!(metadata.catalogs().len(), 0);

        let dyn_conn = DynDriver::connect(&driver, url).await?;
        assert_eq!(dyn_conn.url(), url);
        Ok(())
    }

    #[test]
    fn test_keypair_connection_from_files_and_errors() -> Result<()> {
        let keypair = RS256KeyPair::generate(2048).map_err(|error| IoError(error.to_string()))?;
        let priv_pem = keypair
            .to_pem()
            .map_err(|error| IoError(error.to_string()))?;
        let pub_pem = keypair
            .public_key()
            .to_pem()
            .map_err(|error| IoError(error.to_string()))?;

        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let priv_path = dir.join(format!("rsql_sf_priv_{pid}.pem"));
        let pub_path = dir.join(format!("rsql_sf_pub_{pid}.pem"));
        let bad_path = dir.join(format!("rsql_sf_bad_{pid}.pem"));
        std::fs::write(&priv_path, &priv_pem)?;
        std::fs::write(&pub_path, &pub_pem)?;
        std::fs::write(&bad_path, "not-a-pem")?;

        let make_url = |priv_p: &std::path::Path, pub_p: &std::path::Path| -> Result<String> {
            let url = Url::parse_with_params(
                "snowflake://testuser@acct.snowflakecomputing.com/",
                [
                    ("private_key_file", priv_p.to_string_lossy().as_ref()),
                    ("public_key_file", pub_p.to_string_lossy().as_ref()),
                ],
            )?;
            Ok(url.to_string())
        };

        // Valid keypair connection + non-expired check_jwt_refresh no-op
        let ok_url = make_url(&priv_path, &pub_path)?;
        let mut conn = SnowflakeConnection::new(&ok_url, None)?;
        let initial_expiry = conn.jwt_expires_at;
        conn.check_jwt_refresh()?;
        assert_eq!(conn.jwt_expires_at, initial_expiry);

        // Missing public key file on disk (private key exists)
        let missing_pub = make_url(
            &priv_path,
            &dir.join(format!("rsql_sf_nonexistent_{pid}.pem")),
        )?;
        assert!(SnowflakeConnection::new(&missing_pub, None).is_err());

        // Malformed private key PEM on disk
        let bad_priv = make_url(&bad_path, &pub_path)?;
        assert!(SnowflakeConnection::new(&bad_priv, None).is_err());

        // Malformed public key PEM on disk
        let bad_pub = make_url(&priv_path, &bad_path)?;
        assert!(SnowflakeConnection::new(&bad_pub, None).is_err());

        std::fs::remove_file(&priv_path)?;
        std::fs::remove_file(&pub_path)?;
        std::fs::remove_file(&bad_path)?;
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_and_query_error_paths_and_single_partition() -> Result<()> {
        let mock = MockServer::start().await;
        let database_url = "snowflake://abc123.snowflakecomputing.com/?user=test";
        let mut connection =
            SnowflakeConnection::new(database_url, Some("auth_token".to_string()))?;

        // Network error (unreachable port)
        connection.set_base_url("http://127.0.0.1:1");
        assert!(connection.execute("DELETE FROM t", &[]).await.is_err());

        connection.set_base_url(&mock.uri());

        // Execute: HTTP 500
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        assert!(connection.execute("DELETE FROM t", &[&1i32]).await.is_err());

        // Execute: non-JSON response
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not-json"))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        assert!(connection.execute("DELETE FROM t", &[]).await.is_err());

        // Execute: missing row count
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        assert!(connection.execute("DELETE FROM t", &[]).await.is_err());

        // Execute: non-numeric row count
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": [["nan"]]})))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        assert!(connection.execute("DELETE FROM t", &[]).await.is_err());

        // Query: HTTP 500
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(500))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        assert!(connection.query("SELECT 1", &[]).await.is_err());

        // Query: invalid JSON
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not-json"))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        assert!(connection.query("SELECT 1", &[]).await.is_err());

        // Query: missing statementHandle
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"data": []})))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        assert!(connection.query("SELECT 1", &[]).await.is_err());

        // Query: missing partitionInfo
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statementHandle": "h",
                "resultSetMetaData": { "rowType": [] },
                "data": []
            })))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        assert!(connection.query("SELECT 1", &[]).await.is_err());

        // Query: missing rowType
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statementHandle": "h",
                "resultSetMetaData": { "partitionInfo": [{}] },
                "data": []
            })))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        assert!(connection.query("SELECT 1", &[]).await.is_err());

        // Query: single partition (fetcher = None)
        Mock::given(method("POST"))
            .and(path("/api/v2/statements"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "statementHandle": "h",
                "resultSetMetaData": {
                    "partitionInfo": [{"rowCount": 1}],
                    "rowType": [{"name": "txt", "type": "text", "scale": null}]
                },
                "data": [["only"]]
            })))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        let mut res = connection.query("SELECT 'only'", &[]).await?;
        let row = res
            .next()
            .await?
            .ok_or_else(|| IoError("expected row".to_string()))?;
        assert_eq!(row.get_ref(0)?, ValueRef::Str("only"));
        assert!(res.next().await?.is_none());
        Ok(())
    }
}
