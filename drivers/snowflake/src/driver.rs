use crate::SnowflakeError;
use crate::results::{ColumnDefinition, SnowflakeQueryResult};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use file_type::FileType;
use jiff::civil::DateTime;
use jiff::tz::Offset;
use jiff::{Timestamp, ToSpan};
use jwt_simple::prelude::{Claims, Duration, RS256KeyPair, RS256PublicKey, RSAKeyPairLike};
use reqwest::header::HeaderMap;
use rsql_driver::Error::{InvalidUrl, IoError};
use rsql_driver::{Metadata, QueryResult, Result, ToSql, Value};
use serde_json::json;
use sha2::{Digest, Sha256};
use sqlparser::dialect::{Dialect, SnowflakeDialect};
use std::collections::HashMap;
use std::fmt::Write;
use url::Url;

const DATE_FORMATS: (&str, &str) = ("YYYY-MM-DD", "%Y-%m-%d");
const TIME_FORMATS: (&str, &str) = ("HH24:MI:SS.FF", "%H:%M:%S.%f");
const DATETIME_NO_TZ_FORMATS: (&str, &str) = ("YYYY-MM-DDTHH24:MI:SS.FF", "%Y-%m-%dT%H:%M:%S.%f");
const DATETIME_TZ_FORMATS: (&str, &str) =
    ("YYYY-MM-DDTHH24:MI:SS.FFTZHTZM", "%Y-%m-%dT%H:%M:%S.%f%:z");

#[derive(Debug)]
pub struct Driver;

#[async_trait]
impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "snowflake"
    }

    async fn connect(&self, url: &str) -> Result<Box<dyn rsql_driver::Connection>> {
        let parsed_url = Url::parse(url).map_err(|error| InvalidUrl(error.to_string()))?;
        let password = parsed_url.password().map(ToString::to_string);
        Ok(Box::new(SnowflakeConnection::new(url, password)?))
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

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

    /// Request a subsequent data partition for a given statement handle.
    ///
    /// # Errors
    /// Errors if the request to Snowflake fails.
    async fn request_handle_partition(
        &self,
        handle: &str,
        partition: usize,
    ) -> Result<reqwest::Response> {
        let url = format!("{}/{handle}", self.base_url);

        self.client
            .get(&url)
            .query(&[("partition", partition.to_string())])
            .send()
            .await
            .map_err(SnowflakeError::Request)
            .map_err(|error| IoError(error.to_string()))
    }

    /// If this connection is configured to use a key pair, check if the JWT has expired and refresh it if necessary.
    ///
    /// # Errors
    /// Errors if creating a new client with the key pair fails.
    fn check_jwt_refresh(&mut self) -> Result<()> {
        if let (Some(jwt_expires_at), Some(issuer), Some(subject), Some(key_pair)) = (
            &self.jwt_expires_at,
            &self.issuer,
            &self.subject,
            &self.key_pair,
        ) {
            let now = Offset::UTC.to_datetime(Timestamp::now());
            if *jwt_expires_at < now {
                self.client = Self::new_client_keypair(issuer, subject, key_pair)?;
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
        bindings: &serde_json::Value,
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
        if !bindings.is_null() {
            body.as_object_mut()
                .ok_or_else(|| IoError("Snowflake request body is not a JSON object".to_string()))?
                .insert("bindings".to_string(), bindings.clone());
        }
        self.client
            .post(&self.base_url)
            .body(body.to_string())
            .send()
            .await
            .map_err(SnowflakeError::Request)
            .map_err(|error| IoError(error.to_string()))
    }

    /// Extract raw JSON row data from snowflake response.
    fn extract_data_rows(result_data: &serde_json::Value) -> Result<Vec<serde_json::Value>> {
        let data = result_data
            .get("data")
            .and_then(serde_json::Value::as_array)
            .ok_or(SnowflakeError::ResponseContent(
                "Snowflake Response missing row data".into(),
            ))
            .map_err(|error| IoError(error.to_string()))?;
        Ok(data.clone())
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

#[async_trait]
impl rsql_driver::Connection for SnowflakeConnection {
    fn url(&self) -> &String {
        &self.url
    }

    async fn execute(&mut self, sql: &str, params: &[&dyn ToSql]) -> Result<u64> {
        let values = rsql_driver::to_values(params);
        let bindings = to_snowflake_bindings(&values);
        let response = self
            .request_with_bindings(sql, &bindings)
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
            .ok_or(SnowflakeError::ResponseContent(
                "Query executed: row count not found".into(),
            ))
            .map_err(|error| IoError(error.to_string()))?
            .parse::<u64>()
            .map_err(|e| {
                SnowflakeError::ResponseContent(format!(
                    "Query executed: row count not a number: {e}"
                ))
            })
            .map_err(|error| IoError(error.to_string()))?;
        Ok(row_count)
    }

    async fn query(&mut self, sql: &str, params: &[&dyn ToSql]) -> Result<Box<dyn QueryResult>> {
        let values = rsql_driver::to_values(params);
        let bindings = to_snowflake_bindings(&values);
        let response = self
            .request_with_bindings(sql, &bindings)
            .await?
            .error_for_status()
            .map_err(SnowflakeError::Response)
            .map_err(|error| IoError(error.to_string()))?;
        let response_json: serde_json::Value = response
            .json()
            .await
            .map_err(|e| SnowflakeError::ResponseContent(format!("Error parsing Response: {e}")))
            .map_err(|error| IoError(error.to_string()))?;

        let handle = response_json
            .get("statementHandle")
            .and_then(serde_json::Value::as_str)
            .ok_or(SnowflakeError::ResponseContent(
                "No handle in Response".into(),
            ))
            .map_err(|error| IoError(error.to_string()))?;
        let result_set_metadata = response_json
            .get("resultSetMetaData")
            .ok_or(SnowflakeError::ResponseContent(
                "No result-set metadata in response".into(),
            ))
            .map_err(|error| IoError(error.to_string()))?;
        let partitions = result_set_metadata
            .get("partitionInfo")
            .and_then(serde_json::Value::as_array)
            .ok_or(SnowflakeError::ResponseContent(
                "No partition data in response".into(),
            ))
            .map_err(|error| IoError(error.to_string()))?;
        let column_definitions: Vec<_> = result_set_metadata
            .get("rowType")
            .and_then(serde_json::Value::as_array)
            .ok_or(SnowflakeError::ResponseContent(
                "No ResultSet row type info in response".into(),
            ))
            .map_err(|error| IoError(error.to_string()))?
            .iter()
            .map(ColumnDefinition::try_from_value)
            .collect::<Result<Vec<_>>>()?;

        let column_names: Vec<_> = column_definitions
            .iter()
            .map(|value| value.name().to_string())
            .collect();

        let mut data_rows = Self::extract_data_rows(&response_json)?;
        if partitions.len() > 1 {
            for i in 1..partitions.len() {
                let response = self
                    .request_handle_partition(handle, i)
                    .await?
                    .error_for_status()
                    .map_err(SnowflakeError::Response)
                    .map_err(|error| IoError(error.to_string()))?;
                let response_json: serde_json::Value = response
                    .json()
                    .await
                    .map_err(|e| {
                        SnowflakeError::ResponseContent(format!(
                            "Error parsing partition response: {e}"
                        ))
                    })
                    .map_err(|error| IoError(error.to_string()))?;
                data_rows.extend(Self::extract_data_rows(&response_json)?);
            }
        }

        let query_result = SnowflakeQueryResult::new(column_names, column_definitions, data_rows);
        Ok(Box::new(query_result))
    }

    async fn metadata(&mut self) -> Result<Metadata> {
        Ok(Metadata::with_dialect(self.dialect()))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(SnowflakeDialect {})
    }
}

fn to_snowflake_bindings(values: &[Value]) -> serde_json::Value {
    if values.is_empty() {
        return serde_json::Value::Null;
    }
    let mut bindings = serde_json::Map::new();
    for (i, value) in values.iter().enumerate() {
        let (sf_type, sf_value) = match value {
            Value::Null => ("TEXT", serde_json::Value::Null),
            Value::Bool(v) => ("BOOLEAN", json!(v.to_string())),
            Value::I8(v) => ("FIXED", json!(v.to_string())),
            Value::I16(v) => ("FIXED", json!(v.to_string())),
            Value::I32(v) => ("FIXED", json!(v.to_string())),
            Value::I64(v) => ("FIXED", json!(v.to_string())),
            Value::I128(v) => ("FIXED", json!(v.to_string())),
            Value::U8(v) => ("FIXED", json!(v.to_string())),
            Value::U16(v) => ("FIXED", json!(v.to_string())),
            Value::U32(v) => ("FIXED", json!(v.to_string())),
            Value::U64(v) => ("FIXED", json!(v.to_string())),
            Value::U128(v) => ("FIXED", json!(v.to_string())),
            Value::F32(v) => ("REAL", json!(v.to_string())),
            Value::F64(v) => ("REAL", json!(v.to_string())),
            Value::String(v) => ("TEXT", json!(v)),
            Value::Bytes(v) => {
                let mut hex_str = String::with_capacity(v.len() * 2);
                for byte in v {
                    write!(&mut hex_str, "{byte:02x}").unwrap_or_default();
                }
                ("BINARY", json!(hex_str))
            }
            Value::Decimal(v) => ("FIXED", json!(v.to_string())),
            Value::Date(v) => ("DATE", json!(v.to_string())),
            Value::Time(v) => ("TIME", json!(v.to_string())),
            Value::DateTime(v) => ("TIMESTAMP_NTZ", json!(v.to_string())),
            _ => ("TEXT", json!(value.to_string())),
        };
        let binding = json!({"type": sf_type, "value": sf_value});
        bindings.insert((i + 1).to_string(), binding);
    }
    serde_json::Value::Object(bindings)
}

#[cfg(test)]
mod test {
    use super::*;
    use jiff::civil;
    use jiff::civil::{Date, Time};
    use rsql_driver::Connection;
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
            .mount(&mock)
            .await;

        let database_url = "snowflake://abc123.snowflakecomputing.com/?user=test".to_string();
        let mut connection =
            SnowflakeConnection::new(&database_url, Some("auth_token".to_string()))?;
        assert_eq!(database_url, connection.url().as_str());
        connection.set_base_url(&mock.uri());

        let bytes = vec![0x00u8, 0xab, 0xff];
        let mut result = connection
            .query(
                "SELECT Int, Float, Boolean, Time, Date, DateTimeNTZ, DateTimeTZ, FROM table LIMIT 2", &[&bytes]
            )
            .await?;
        assert_eq!(
            result.next().await.cloned(),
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
        assert_eq!(
            result.next().await.cloned(),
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
        Ok(())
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
        assert!(result.is_null());
    }

    #[test]
    fn test_to_snowflake_bindings_with_values() {
        let values = vec![
            Value::I32(42),
            Value::String("hello".to_string()),
            Value::Null,
            Value::F64(1.5),
            Value::Bool(true),
            Value::Bytes(vec![0x00, 0xab, 0xff]),
        ];
        let result = to_snowflake_bindings(&values);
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
}
