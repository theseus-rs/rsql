use aws_config::{AppName, Region};
use aws_credential_types::Credentials;
use aws_sdk_s3::Client;
use aws_sdk_s3::config::timeout::TimeoutConfig;
use aws_smithy_http_client::proxy::ProxyConfig;
use aws_smithy_http_client::tls;
use aws_smithy_runtime_api::client::dns::{DnsFuture, ResolveDns, ResolveDnsError};
use aws_smithy_runtime_api::client::http::SharedHttpClient;
use file_type::FileType;
use rsql_driver::{
    BoxFuture, Connection, DEFAULT_MAX_DECOMPRESSED_BYTES, DriverManager, Error, Result,
    ScopedConnection, file_path_to_url, is_private_or_reserved_ip, is_sensitive_query_key,
    parse_bounded_byte_limit, percent_decode, resolve_and_validate_host, sanitize_temp_file_name,
    sniff_file_type_async, validate_http_scheme,
};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;
use tokio::fs::File;
use tokio::io::{AsyncWriteExt, BufWriter};
use tracing::debug;
use url::{Host, Url, form_urlencoded};

const PACKAGE_NAME: &str = env!("CARGO_PKG_NAME");
const WRITE_BUFFER_BYTES: usize = 256 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Debug)]
struct SsrfSafeDnsResolver;

impl ResolveDns for SsrfSafeDnsResolver {
    fn resolve_dns<'a>(&'a self, name: &'a str) -> DnsFuture<'a> {
        let host = name.to_string();
        DnsFuture::new(async move {
            let addrs = resolve_and_validate_host(&host, 0, false)
                .await
                .map_err(ResolveDnsError::new)?;
            Ok(addrs.into_iter().map(|addr| addr.ip()).collect())
        })
    }
}

fn build_ssrf_safe_http_client() -> SharedHttpClient {
    aws_smithy_http_client::Builder::new().build_with_connector_fn(
        |settings, runtime_components| {
            let mut builder =
                aws_smithy_http_client::Connector::builder().proxy_config(ProxyConfig::disabled());
            if let Some(settings) = settings {
                builder = builder.connector_settings(settings.clone());
            }
            if let Some(sleep_impl) =
                runtime_components.and_then(aws_sdk_s3::config::RuntimeComponents::sleep_impl)
            {
                builder = builder.sleep_impl(sleep_impl);
            }
            builder
                .tls_provider(tls::Provider::Rustls(
                    tls::rustls_provider::CryptoMode::AwsLc,
                ))
                .build_with_resolver(SsrfSafeDnsResolver)
        },
    )
}

fn parse_max_response_bytes(url: &Url) -> Result<u64> {
    let has_response = url.query_pairs().any(|(k, _)| k == "max_response_bytes");
    let has_decomp = url
        .query_pairs()
        .any(|(k, _)| k == "max_decompressed_bytes");
    let response_limit = if has_response {
        Some(parse_bounded_byte_limit(
            url,
            "max_response_bytes",
            DEFAULT_MAX_DECOMPRESSED_BYTES,
            DEFAULT_MAX_DECOMPRESSED_BYTES,
        )?)
    } else {
        None
    };
    let decomp_limit = if has_decomp {
        Some(parse_bounded_byte_limit(
            url,
            "max_decompressed_bytes",
            DEFAULT_MAX_DECOMPRESSED_BYTES,
            DEFAULT_MAX_DECOMPRESSED_BYTES,
        )?)
    } else {
        None
    };
    Ok(match (response_limit, decomp_limit) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => DEFAULT_MAX_DECOMPRESSED_BYTES,
    })
}

fn parse_bool_param(
    parameters: &HashMap<String, String>,
    key: &str,
    default: bool,
) -> Result<bool> {
    match parameters.get(key) {
        Some(value) => value
            .parse::<bool>()
            .map_err(|error| Error::invalid_url(format!("Invalid {key} value '{value}': {error}"))),
        None => Ok(default),
    }
}

fn filter_delegated_query(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let mut serializer = form_urlencoded::Serializer::new(String::new());
    let mut has_pairs = false;
    for (key, value) in parsed.query_pairs() {
        if key == "_headers"
            || is_sensitive_query_key(&key)
            || matches!(
                key.as_ref(),
                "scheme"
                    | "region"
                    | "force_path_style"
                    | "session_token"
                    | "max_response_bytes"
                    | "allow_private_ips"
                    | "use_ambient_credentials"
            )
        {
            continue;
        }
        serializer.append_pair(&key, &value);
        has_pairs = true;
    }
    has_pairs.then(|| serializer.finish())
}

fn sanitize_s3_file_name(key: &str) -> Result<String> {
    let Some(raw_segment) = key.split('/').next_back().filter(|name| !name.is_empty()) else {
        return Err(Error::io("Invalid S3 URL; no file".to_string()));
    };
    let tail = raw_segment
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or_default()
        .rsplit(':')
        .next()
        .unwrap_or_default();
    let cleaned: String = tail
        .chars()
        .filter(|&c| !c.is_control() && c != '/' && c != '\\' && c != ':')
        .collect();
    Ok(sanitize_temp_file_name(&cleaned, "object"))
}

/// Driver that connects to a Simple Storage Service (S3).
#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "s3"
    }

    fn connect<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Connection>>> {
        Box::pin(async move {
            let temp_dir = tokio::task::spawn_blocking(TempDir::new)
                .await
                .map_err(|error| {
                    Error::io(format!("Failed to create temp directory task: {error}"))
                })??;
            let (file_path, file_type) = Self::retrieve_file(url, temp_dir.path()).await?;

            debug!("temp_dir: {temp_dir:?}; file_path: {file_path:?}");
            let driver = DriverManager::get_by_file_type(file_type)?;
            match driver {
                Some(driver) => {
                    let safe_query = filter_delegated_query(url);
                    let target_url = file_path_to_url(
                        driver.identifier(),
                        &file_path,
                        safe_query.as_deref().unwrap_or(""),
                    );
                    let connection = driver.connect(target_url.as_str()).await?;
                    Ok(Box::new(ScopedConnection::new(connection, temp_dir))
                        as Box<dyn Connection>)
                }
                None => Err(Error::io(format!(
                    "{}: {:?}",
                    file_path.display(),
                    file_type.media_types()
                ))),
            }
        })
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

fn is_valid_aws_region(region: &str) -> bool {
    !region.is_empty()
        && region.len() <= 63
        && !region.starts_with('-')
        && !region.ends_with('-')
        && region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

impl Driver {
    async fn retrieve_file(url: &str, temp_dir: &Path) -> Result<(PathBuf, &'static FileType)> {
        let parsed_url = Url::parse(url)?;
        let parameters: HashMap<String, String> = parsed_url.query_pairs().into_owned().collect();
        let max_response_bytes = parse_max_response_bytes(&parsed_url)?;
        let allow_private_ips = parse_bool_param(&parameters, "allow_private_ips", false)?;
        let use_ambient_credentials =
            parse_bool_param(&parameters, "use_ambient_credentials", false)?;
        let force_path_style = if parameters.contains_key("force_path_style") {
            Some(parse_bool_param(&parameters, "force_path_style", false)?)
        } else {
            None
        };
        let use_endpoint_url = parameters.contains_key("scheme");
        let explicit_credentials = Self::credentials(&parsed_url, &parameters)?;
        let raw_path = parsed_url.path().trim_start_matches('/');
        let (bucket, key) = if use_endpoint_url {
            let Some((raw_bucket, raw_key)) = raw_path.split_once('/') else {
                return Err(Error::io("Invalid S3 URL; no bucket".to_string()));
            };
            (
                percent_decode(raw_bucket).into_owned(),
                percent_decode(raw_key).into_owned(),
            )
        } else {
            let Some(host) = parsed_url.host_str() else {
                return Err(Error::io("Invalid S3 URL; no bucket (host) ".to_string()));
            };
            (host.to_string(), percent_decode(raw_path).into_owned())
        };
        let file_name = sanitize_s3_file_name(&key)?;

        let region = Self::region(&parameters)?;
        let endpoint_url = if use_endpoint_url {
            Some(Self::validate_endpoint_url(
                &parsed_url,
                &parameters,
                explicit_credentials.as_ref(),
                use_ambient_credentials,
                allow_private_ips,
            )?)
        } else {
            None
        };

        let load_ambient = !use_endpoint_url || use_ambient_credentials;
        let sdk_config = if load_ambient {
            Some(aws_config::from_env().load().await)
        } else {
            None
        };
        let config = Self::client_config(
            sdk_config.as_ref(),
            explicit_credentials,
            region,
            endpoint_url.as_deref(),
            force_path_style,
            allow_private_ips,
        );
        let client = Client::from_conf(config);
        let object = client
            .get_object()
            .bucket(&bucket)
            .key(&key)
            .send()
            .await
            .map_err(|error| Error::io(format!("Error getting object from S3: {error:?}")))?;

        if let Some(content_len) = object.content_length()
            && u64::try_from(content_len).is_ok_and(|len| len > max_response_bytes)
        {
            return Err(Error::io(format!(
                "S3 object exceeds maximum allowed size of {max_response_bytes} bytes"
            )));
        }

        tokio::fs::create_dir_all(temp_dir)
            .await
            .map_err(Error::io_from)?;
        let file_path = temp_dir.join(&file_name);
        if file_path.parent() != Some(temp_dir) {
            return Err(Error::io(format!(
                "Invalid S3 object file name: {file_name}"
            )));
        }
        let file = File::create_new(&file_path).await.map_err(Error::io_from)?;
        let mut writer = BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);

        Self::download(object.body, &mut writer, max_response_bytes).await?;

        let content_type = object
            .content_type
            .as_deref()
            .unwrap_or("application/octet-stream");
        let file_type = Self::file_type(content_type, &file_path).await?;
        Ok((file_path, file_type))
    }

    fn validate_endpoint_url(
        parsed_url: &Url,
        parameters: &HashMap<String, String>,
        explicit_credentials: Option<&Credentials>,
        use_ambient_credentials: bool,
        allow_private_ips: bool,
    ) -> Result<String> {
        let Some(endpoint_url) = Self::endpoint_url(parsed_url, parameters)? else {
            return Err(Error::io(
                "Invalid S3 URL; no endpoint url defined".to_string(),
            ));
        };
        let parsed_endpoint = Url::parse(&endpoint_url)?;
        if explicit_credentials.is_none()
            && use_ambient_credentials
            && parsed_endpoint.scheme() == "http"
        {
            return Err(Error::invalid_url(
                "Refusing to send ambient AWS credentials over cleartext scheme=http; provide explicit URL credentials or use scheme=https",
            ));
        }
        if !allow_private_ips {
            match parsed_endpoint.host() {
                Some(Host::Ipv4(ip)) if is_private_or_reserved_ip(std::net::IpAddr::V4(ip)) => {
                    return Err(Error::invalid_url(format!(
                        "S3 endpoint cannot target private/reserved IP {ip} unless allow_private_ips=true"
                    )));
                }
                Some(Host::Ipv6(ip)) if is_private_or_reserved_ip(std::net::IpAddr::V6(ip)) => {
                    return Err(Error::invalid_url(format!(
                        "S3 endpoint cannot target private/reserved IP {ip} unless allow_private_ips=true"
                    )));
                }
                Some(Host::Domain(domain)) => {
                    let normalized = domain.trim_end_matches('.').to_ascii_lowercase();
                    if normalized == "localhost" || normalized.ends_with(".localhost") {
                        return Err(Error::invalid_url(
                            "S3 endpoint cannot target localhost unless allow_private_ips=true",
                        ));
                    }
                }
                _ => {}
            }
        }
        Ok(endpoint_url)
    }

    fn client_config(
        sdk_config: Option<&aws_config::SdkConfig>,
        explicit_credentials: Option<Credentials>,
        region: Option<Region>,
        endpoint_url: Option<&str>,
        force_path_style: Option<bool>,
        allow_private_ips: bool,
    ) -> aws_sdk_s3::Config {
        let timeout_config = TimeoutConfig::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .operation_attempt_timeout(REQUEST_TIMEOUT)
            .operation_timeout(REQUEST_TIMEOUT)
            .build();
        let mut config_builder = match sdk_config {
            Some(sdk) => aws_sdk_s3::config::Builder::from(sdk),
            None => aws_sdk_s3::config::Builder::new().behavior_version_latest(),
        }
        .timeout_config(timeout_config);

        if !allow_private_ips {
            config_builder = config_builder.http_client(build_ssrf_safe_http_client());
        }

        config_builder.set_app_name(AppName::new(PACKAGE_NAME).ok());
        if let Some(credentials) = explicit_credentials {
            config_builder = config_builder.credentials_provider(credentials);
        }
        if let Some(region) = region {
            config_builder = config_builder.region(region);
        } else if sdk_config.is_none() {
            config_builder = config_builder.region(Region::new("us-east-1"));
        }
        if let Some(endpoint_url) = endpoint_url {
            config_builder = config_builder.endpoint_url(endpoint_url);
        }
        if let Some(force_path_style) = force_path_style {
            config_builder = config_builder.force_path_style(force_path_style);
        }

        config_builder.build()
    }

    async fn download(
        mut body: aws_sdk_s3::primitives::ByteStream,
        writer: &mut (impl tokio::io::AsyncWrite + Unpin),
        max_response_bytes: u64,
    ) -> Result<()> {
        let mut bytes_written: u64 = 0;

        while let Some(bytes) = body.try_next().await.map_err(|error| {
            Error::io(format!("Failed to read from S3 download stream: {error:?}"))
        })? {
            let chunk_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            bytes_written = bytes_written.saturating_add(chunk_len);
            if bytes_written > max_response_bytes {
                return Err(Error::io(format!(
                    "S3 object exceeds maximum allowed size of {max_response_bytes} bytes"
                )));
            }
            writer.write_all(&bytes).await?;
        }
        writer.flush().await?;

        Ok(())
    }

    async fn file_type(content_type: &str, file_path: &Path) -> Result<&'static FileType> {
        let media_type = content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if !["text/plain", "application/octet-stream"].contains(&media_type.as_str()) {
            let file_types = FileType::from_media_type(media_type);
            if let Some(file_type) = file_types.first() {
                return Ok(file_type);
            }
        }
        sniff_file_type_async(file_path.to_path_buf()).await
    }

    fn credentials(
        parsed_url: &Url,
        parameters: &HashMap<String, String>,
    ) -> Result<Option<Credentials>> {
        let username = parsed_url.username();
        let raw_password = parsed_url.password();
        if username.is_empty() && raw_password.is_none() {
            return Ok(None);
        }
        let Some(raw_password) = raw_password else {
            return Err(Error::invalid_url(
                "S3 URL specifies an access key without a secret key",
            ));
        };
        if username.is_empty() {
            return Err(Error::invalid_url(
                "S3 URL specifies a secret key without an access key",
            ));
        }

        let access_key = percent_decode(username).into_owned();
        let secret_key = percent_decode(raw_password).into_owned();
        let session_token = parameters.get("session_token").cloned();
        Ok(Some(Credentials::from_keys(
            access_key,
            secret_key,
            session_token,
        )))
    }

    fn region(parameters: &HashMap<String, String>) -> Result<Option<Region>> {
        match parameters.get("region") {
            Some(region) => {
                if !is_valid_aws_region(region) {
                    return Err(Error::invalid_url(format!(
                        "Invalid S3 AWS region '{region}'; expected a single lowercase DNS label (1..=63 ASCII [a-z0-9-])"
                    )));
                }
                Ok(Some(Region::new(region.clone())))
            }
            None => Ok(None),
        }
    }

    fn endpoint_url(
        parsed_url: &Url,
        parameters: &HashMap<String, String>,
    ) -> Result<Option<String>> {
        let Some(host) = parsed_url.host_str() else {
            return Ok(None);
        };
        let scheme =
            validate_http_scheme(parameters.get("scheme").map_or("https", String::as_str))?;
        let default_port = if scheme == "http" { 80 } else { 443 };
        let port = parsed_url.port().unwrap_or(default_port);
        Ok(Some(format!("{scheme}://{host}:{port}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::Driver as _;

    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic on mismatch"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_driver_metadata_and_helpers() -> Result<()> {
        assert_eq!(Driver.identifier(), "s3");
        let ft = FileType::from_media_type("text/csv")
            .first()
            .expect("CSV file type");
        assert!(!Driver.supports_file_type(ft));

        let parsed = Url::parse(
            "s3://access:secret@localhost:9000/bucket/key.csv?region=us-east-1&scheme=http&session_token=tok",
        )?;
        let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();

        let creds = Driver::credentials(&parsed, &params)?;
        assert!(creds.is_some());
        assert_eq!(
            Driver::region(&params)?.map(|r| r.as_ref().to_string()),
            Some("us-east-1".to_string())
        );
        assert!(Driver::region(&HashMap::new())?.is_none());
        assert_eq!(
            Driver::endpoint_url(&parsed, &params)?,
            Some("http://localhost:9000".to_string())
        );

        let default_port_url = Url::parse("s3://ak:sk@my-bucket/file.csv")?;
        // Default port for scheme=http is 80
        assert_eq!(
            Driver::endpoint_url(&default_port_url, &params)?,
            Some("http://my-bucket:80".to_string())
        );
        // Default port for scheme=https is 443
        assert_eq!(
            Driver::endpoint_url(&default_port_url, &HashMap::new())?,
            Some("https://my-bucket:443".to_string())
        );
        let no_host = Url::parse("s3:///bucket/file.csv")?;
        assert!(Driver::endpoint_url(&no_host, &params)?.is_none());

        let no_user = Url::parse("s3://bucket/key.csv")?;
        assert!(Driver::credentials(&no_user, &HashMap::new())?.is_none());

        // Partial URL credentials must be rejected (CRITICAL-6)
        let partial_user = Url::parse("s3://onlyuser@bucket/key.csv")?;
        assert!(Driver::credentials(&partial_user, &HashMap::new()).is_err());
        let partial_pass = Url::parse("s3://:onlypass@bucket/key.csv")?;
        assert!(Driver::credentials(&partial_pass, &HashMap::new()).is_err());

        // Percent-decoded AWS secret key with `/` and `+`
        let encoded_url = Url::parse("s3://ak%2F1:sk%2F%2B%3D@my-bucket/file.csv")?;
        let encoded_creds = Driver::credentials(&encoded_url, &HashMap::new())?
            .expect("expected decoded credentials");
        assert_eq!(encoded_creds.access_key_id(), "ak/1");
        assert_eq!(encoded_creds.secret_access_key(), "sk/+=");

        // Invalid scheme rejected
        let mut bad_scheme = HashMap::new();
        bad_scheme.insert("scheme".to_string(), "http://evil.com#".to_string());
        assert!(Driver::endpoint_url(&default_port_url, &bad_scheme).is_err());

        // Windows backslash, drive-prefix, and reserved DOS device names sanitized
        let temp_dir = TempDir::new()?;
        for key in [
            "..\\..\\outside.csv",
            "C:\\outside.csv",
            "C:outside.csv",
            "dir/..\\..\\escape.parquet",
            "..",
            "CON.csv",
        ] {
            let safe = sanitize_s3_file_name(key)?;
            let joined = temp_dir.path().join(&safe);
            assert_eq!(
                joined.parent(),
                Some(temp_dir.path()),
                "key {key} escaped temp_dir as {joined:?}"
            );
            assert!(!rsql_driver::is_windows_reserved_device_name(&safe));
        }

        // Sensitive and internal query params stripped from delegated URL
        assert_eq!(
            filter_delegated_query(
                "s3://ak:sk@bucket/file.csv?session_token=secret&region=us-east-1&allow_private_ips=true&max_response_bytes=100&has_header=true"
            )
            .as_deref(),
            Some("has_header=true")
        );

        let dir = TempDir::new()?;
        let csv_path = dir.path().join("sample.csv");
        std::fs::write(&csv_path, "a,b\n1,2\n")?;
        let ft = Driver::file_type("text/csv; charset=utf-8", &csv_path).await?;
        assert!(ft.media_types().contains(&"text/csv"));
        let unknown = Driver::file_type("application/x-rsql-unknown", &csv_path).await?;
        assert_eq!(
            unknown,
            FileType::try_from_file(&csv_path).map_err(Error::io_from)?
        );
        let fallback = Driver::file_type("text/plain; charset=utf-8", &csv_path).await?;
        assert_ne!(fallback.extensions(), [] as [&str; 0]);
        let fallback_octet = Driver::file_type("application/octet-stream", &csv_path).await?;
        assert_ne!(fallback_octet.extensions(), [] as [&str; 0]);
        Ok(())
    }

    #[tokio::test]
    async fn test_retrieve_file_url_validation() {
        let dir = TempDir::new().expect("temp dir");
        assert!(
            Driver::retrieve_file("s3://localhost:9000/onlybucket?scheme=http", dir.path())
                .await
                .is_err()
        );
        assert!(
            Driver::retrieve_file("s3:///no-host", dir.path())
                .await
                .is_err()
        );
        assert!(
            Driver::retrieve_file("s3:///bucket/key?scheme=http", dir.path())
                .await
                .is_err()
        );
        assert!(
            Driver::retrieve_file("s3://bucket/", dir.path())
                .await
                .is_err()
        );
        // Invalid force_path_style boolean rejected
        assert!(
            Driver::retrieve_file(
                "s3://ak:sk@127.0.0.1:1/bucket/file.csv?scheme=http&force_path_style=notabool",
                dir.path(),
            )
            .await
            .is_err()
        );
        // Invalid max_response_bytes rejected
        assert!(
            Driver::retrieve_file(
                "s3://ak:sk@127.0.0.1:1/bucket/file.csv?scheme=http&max_response_bytes=0",
                dir.path(),
            )
            .await
            .is_err()
        );
        // Over-cap max_response_bytes rejected (HIGH-6)
        let huge_s3 = format!(
            "s3://ak:sk@127.0.0.1:1/bucket/file.csv?scheme=http&max_response_bytes={}",
            u64::MAX
        );
        assert!(Driver::retrieve_file(&huge_s3, dir.path()).await.is_err());

        // Ambient credentials over cleartext scheme=http rejected (CRITICAL-6)
        let cleartext_ambient = Driver::retrieve_file(
            "s3://example.com:80/bucket/file.csv?scheme=http&use_ambient_credentials=true",
            dir.path(),
        )
        .await
        .expect_err("ambient credentials over http must be rejected");
        assert!(cleartext_ambient.to_string().contains("cleartext"));

        // Dial-time SsrfSafeDnsResolver rejects private/loopback hosts directly (CRITICAL-5)
        let resolver = SsrfSafeDnsResolver;
        assert!(resolver.resolve_dns("127.0.0.1").await.is_err());
        assert!(resolver.resolve_dns("169.254.169.254").await.is_err());
        assert!(resolver.resolve_dns("localhost").await.is_err());
        assert!(resolver.resolve_dns("localhost.").await.is_err());

        // SSRF blocks private custom endpoint without allow_private_ips=true
        let ssrf_err = Driver::retrieve_file(
            "s3://ak:sk@169.254.169.254:80/bucket/file.csv?scheme=http&region=us-east-1",
            dir.path(),
        )
        .await
        .expect_err("private custom S3 endpoint must be blocked");
        assert!(
            ssrf_err.to_string().contains("private")
                || ssrf_err.to_string().contains("reserved")
                || ssrf_err.to_string().contains("SSRF")
        );
        assert!(
            Driver::retrieve_file(
                "s3://ak:sk@127.0.0.1:1/bucket/file.csv?scheme=http&region=us-east-1&force_path_style=true&allow_private_ips=true",
                dir.path(),
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn interrupted_download_reports_the_stream_error() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("interrupted");
        std::fs::write(&path, b"data").unwrap();
        // A path-based ByteStream opens the file lazily on its first read.
        let body = aws_sdk_s3::primitives::ByteStream::from_path(&path)
            .await
            .unwrap();
        std::fs::remove_file(path).unwrap();
        let mut output = Vec::new();
        let error = Driver::download(body, &mut output, DEFAULT_MAX_DECOMPRESSED_BYTES)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Failed to read from S3 download stream")
        );
        assert_eq!(output, Vec::<u8>::new());
    }

    #[test]
    fn default_bucket_url_inherits_sdk_region() {
        let sdk = aws_config::SdkConfig::builder()
            .region(Region::new("us-west-1"))
            .build();
        let config = Driver::client_config(Some(&sdk), None, None, None, None, false);
        assert_eq!(config.region(), Some(&Region::new("us-west-1")));
    }
}
