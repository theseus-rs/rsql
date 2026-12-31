use file_type::FileType;
use futures_util::StreamExt;
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, LOCATION};
use rsql_driver::{
    BoxFuture, Connection, DEFAULT_MAX_DECOMPRESSED_BYTES, DriverManager, Error, Result,
    ScopedConnection, file_path_to_url, is_private_or_reserved_ip, is_sensitive_query_key,
    parse_bounded_byte_limit, percent_decode, redact_url, resolve_and_validate_host,
    sanitize_temp_file_name, sniff_file_type_async, validate_http_scheme,
};
use std::collections::HashSet;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncWriteExt, BufWriter};
use tracing::debug;
use url::{Host, Url, form_urlencoded};

const WRITE_BUFFER_BYTES: usize = 128 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_REDIRECTS: usize = 10;
const REDACTED_VALUE: &str = "***";

struct SsrfSafeResolver;

impl reqwest::dns::Resolve for SsrfSafeResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs = resolve_and_validate_host(&host, 0, false)
                .await
                .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
            let iter: reqwest::dns::Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

fn is_sensitive_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-auth-token"
    ) || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("key")
        || lower.contains("auth")
        || lower.contains("password")
        || lower.contains("credential")
}

fn redact_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(k, v)| {
            let value = if is_sensitive_header(k) {
                REDACTED_VALUE.to_string()
            } else {
                v.clone()
            };
            (k.clone(), value)
        })
        .collect()
}

fn format_reqwest_error(error: reqwest::Error) -> String {
    let redacted_url = error.url().map(|url| redact_url(url.as_str()));
    let base = error.without_url();
    match redacted_url {
        Some(url) => format!("{base} for url ({url})"),
        None => base.to_string(),
    }
}

#[cfg_attr(
    any(
        feature = "tls-native-tls",
        feature = "tls-rustls-aws-lc-rs",
        feature = "tls-rustls-ring"
    ),
    expect(
        clippy::unnecessary_wraps,
        reason = "returns Err when compiled without any TLS backend feature"
    )
)]
fn ensure_tls_available(url: &Url) -> Result<()> {
    if url.scheme().eq_ignore_ascii_case("https") {
        #[cfg(not(any(
            feature = "tls-native-tls",
            feature = "tls-rustls-aws-lc-rs",
            feature = "tls-rustls-ring"
        )))]
        {
            return Err(Error::io(
                "HTTPS connections require a TLS backend feature (enable one of: tls-native-tls, tls-rustls-ring, tls-rustls-aws-lc-rs)",
            ));
        }
    }
    Ok(())
}

fn validate_request_host(url: &Url, allow_private_ips: bool) -> Result<()> {
    if allow_private_ips {
        return Ok(());
    }
    match url.host() {
        Some(Host::Ipv4(ip)) => {
            if is_private_or_reserved_ip(IpAddr::V4(ip)) {
                return Err(Error::io(format!(
                    "Refusing HTTP request to private or reserved IP address {ip}; pass ?allow_private_ips=true to opt in"
                )));
            }
            Ok(())
        }
        Some(Host::Ipv6(ip)) => {
            if is_private_or_reserved_ip(IpAddr::V6(ip)) {
                return Err(Error::io(format!(
                    "Refusing HTTP request to private or reserved IP address {ip}; pass ?allow_private_ips=true to opt in"
                )));
            }
            Ok(())
        }
        Some(Host::Domain(domain)) => {
            let lower = domain.trim_end_matches('.').to_ascii_lowercase();
            if lower == "localhost" || lower.ends_with(".localhost") {
                return Err(Error::io(format!(
                    "Refusing HTTP request to local host '{domain}'; pass ?allow_private_ips=true to opt in"
                )));
            }
            Ok(())
        }
        None => Err(Error::invalid_url("HTTP URL is missing a host")),
    }
}

fn parse_allow_private_ips(url: &Url) -> Result<bool> {
    let mut allow = false;
    for (key, value) in url.query_pairs() {
        if key == "allow_private_ips" {
            allow = value.parse::<bool>().map_err(|error| {
                Error::invalid_url(format!(
                    "Invalid allow_private_ips value '{value}': {error}"
                ))
            })?;
        }
    }
    Ok(allow)
}

fn is_internal_upstream_param(key: &str) -> bool {
    matches!(
        key,
        "_headers" | "max_response_bytes" | "max_decompressed_bytes" | "allow_private_ips"
    )
}

/// Removes internal rsql query parameters from a raw query string while keeping all remaining
/// `key=value` segments byte-for-byte intact so presigned SigV4/GCS/SAS URLs are not re-encoded.
fn strip_internal_query_params(raw_query: &str) -> Option<String> {
    let mut kept = Vec::new();
    for segment in raw_query.split('&') {
        if segment.is_empty() {
            continue;
        }
        let raw_key = segment.split_once('=').map_or(segment, |(k, _)| k);
        let decoded_key = form_urlencoded::parse(raw_key.as_bytes())
            .next()
            .map(|(k, _)| k);
        if decoded_key
            .as_deref()
            .is_some_and(is_internal_upstream_param)
        {
            continue;
        }
        kept.push(segment);
    }
    if kept.is_empty() {
        None
    } else {
        Some(kept.join("&"))
    }
}

async fn write_bounded_response(
    response: reqwest::Response,
    file_path: &Path,
    max_response_bytes: u64,
) -> Result<()> {
    if let Some(parent) = file_path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|error| Error::io(error.to_string()))?;
    }
    let file = tokio::fs::File::create_new(file_path)
        .await
        .map_err(|error| Error::io(error.to_string()))?;
    let mut writer = BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);
    let mut stream = response.bytes_stream();
    let mut bytes_written: u64 = 0;
    while let Some(item) = stream.next().await {
        let item = item.map_err(|error| Error::io(format_reqwest_error(error)))?;
        let chunk_len = u64::try_from(item.len()).unwrap_or(u64::MAX);
        bytes_written = bytes_written.saturating_add(chunk_len);
        if bytes_written > max_response_bytes {
            return Err(Error::io(format!(
                "HTTP response exceeds maximum allowed size of {max_response_bytes} bytes"
            )));
        }
        writer
            .write_all(&item)
            .await
            .map_err(|error| Error::io(error.to_string()))?;
    }
    writer
        .flush()
        .await
        .map_err(|error| Error::io(error.to_string()))?;
    Ok(())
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

fn filter_delegated_query(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let mut serializer = form_urlencoded::Serializer::new(String::new());
    let mut has_pairs = false;
    for (key, value) in parsed.query_pairs() {
        if key == "_headers"
            || key == "max_response_bytes"
            || key == "allow_private_ips"
            || is_sensitive_query_key(&key)
        {
            continue;
        }
        serializer.append_pair(&key, &value);
        has_pairs = true;
    }
    has_pairs.then(|| serializer.finish())
}

fn sanitize_url_file_name(path: &str) -> String {
    let decoded = percent_decode(path);
    let raw_segment = decoded.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = raw_segment
        .chars()
        .filter(|&c| !c.is_control() && c != '/' && c != '\\' && c != ':')
        .collect();
    sanitize_temp_file_name(&cleaned, "response")
}

#[cfg(feature = "tls-rustls-ring")]
#[expect(
    deprecated,
    reason = "tls-rustls-ring explicitly selects the ring crypto provider"
)]
fn install_rustls_ring_provider() {
    let _install_result = rustls::crypto::ring::default_provider().install_default();
}

const fn is_redirect_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn resolve_redirect_target(current_url: &Url, location: &str) -> Result<Url> {
    let next_url = current_url
        .join(location)
        .map_err(|error| Error::io(format!("Invalid redirect Location '{location}': {error}")))?;
    let next_scheme = validate_http_scheme(next_url.scheme())
        .map_err(|error| Error::io(format!("Refusing redirect: {error}")))?;
    if current_url.scheme() == "https" && next_scheme == "http" {
        return Err(Error::io(
            "Refusing insecure redirect downgrade from https to http",
        ));
    }
    Ok(next_url)
}

fn strip_sensitive_headers(headers: &mut HeaderMap) {
    let sensitive_names: Vec<HeaderName> = headers
        .keys()
        .filter(|name| {
            is_sensitive_header(name.as_str())
                || headers.get_all(*name).iter().any(HeaderValue::is_sensitive)
        })
        .cloned()
        .collect();
    for name in sensitive_names {
        headers.remove(&name);
    }
}

async fn send_with_redirects(
    client: &reqwest::Client,
    initial_url: Url,
    mut headers: HeaderMap,
    allow_private_ips: bool,
) -> Result<reqwest::Response> {
    let mut current_url = initial_url;
    let mut redirects = 0usize;

    loop {
        ensure_tls_available(&current_url)?;
        validate_request_host(&current_url, allow_private_ips)?;

        let response = client
            .get(current_url.as_str())
            .headers(headers.clone())
            .send()
            .await
            .map_err(|error| Error::io(format_reqwest_error(error)))?;

        if !is_redirect_status(response.status()) {
            return response
                .error_for_status()
                .map_err(|error| Error::io(format_reqwest_error(error)));
        }

        if redirects >= MAX_REDIRECTS {
            return Err(Error::io(format!(
                "Too many HTTP redirects (exceeded limit of {MAX_REDIRECTS})"
            )));
        }

        let location = response
            .headers()
            .get(LOCATION)
            .ok_or_else(|| {
                Error::io(format!(
                    "HTTP {} redirect missing Location header",
                    response.status()
                ))
            })?
            .to_str()
            .map_err(|error| Error::io(format!("Invalid redirect Location header: {error}")))?;

        let next_url = resolve_redirect_target(&current_url, location)?;
        if next_url.origin() != current_url.origin() {
            strip_sensitive_headers(&mut headers);
        }
        current_url = next_url;
        redirects += 1;
    }
}

fn build_http_client(allow_private_ips: bool) -> core::result::Result<reqwest::Client, String> {
    #[cfg(feature = "tls-rustls-ring")]
    install_rustls_ring_provider();
    let mut builder = reqwest::ClientBuilder::new()
        .no_gzip()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT);
    if !allow_private_ips {
        builder = builder.no_proxy().dns_resolver(SsrfSafeResolver);
    }
    builder.build().map_err(format_reqwest_error)
}

static SHARED_HTTP_CLIENT: LazyLock<core::result::Result<reqwest::Client, String>> =
    LazyLock::new(|| build_http_client(false));

static SHARED_PRIVATE_HTTP_CLIENT: LazyLock<core::result::Result<reqwest::Client, String>> =
    LazyLock::new(|| build_http_client(true));

/// Connects to an `http://` URL using the shared HTTP/HTTPS download pipeline.
///
/// Validates that the initial URL uses the `http` scheme.
pub fn connect_http(url: &str) -> BoxFuture<'_, Result<Box<dyn Connection>>> {
    Box::pin(connect_with_scheme(url, "http"))
}

async fn connect_with_scheme(url: &str, expected_scheme: &str) -> Result<Box<dyn Connection>> {
    let parsed = Url::parse(url)?;
    if !parsed.scheme().eq_ignore_ascii_case(expected_scheme) {
        return Err(Error::invalid_url(format!(
            "Invalid scheme '{}' for {expected_scheme} driver; expected '{expected_scheme}'",
            parsed.scheme()
        )));
    }
    let temp_dir = tokio::task::spawn_blocking(TempDir::new)
        .await
        .map_err(|error| Error::io(format!("Failed to create temp directory task: {error}")))??;
    let (request_headers, file_path, file_type, response_headers) =
        Driver::retrieve_file(url, temp_dir.path()).await?;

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
            let mut connection = driver.connect(target_url.as_str()).await?;
            let redacted_request = redact_headers(&request_headers);
            let redacted_response = redact_headers(&response_headers);
            create_header_tables(&mut connection, &redacted_request, &redacted_response).await?;
            Ok(Box::new(ScopedConnection::new(connection, temp_dir)) as Box<dyn Connection>)
        }
        None => Err(Error::io(format!(
            "{}: {:?}",
            file_path.display(),
            file_type.media_types()
        ))),
    }
}

#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "https"
    }

    fn connect<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Connection>>> {
        Box::pin(connect_with_scheme(url, "https"))
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

impl Driver {
    async fn retrieve_file(
        url: &str,
        temp_dir: &Path,
    ) -> Result<(
        Vec<(String, String)>,
        PathBuf,
        &'static FileType,
        Vec<(String, String)>,
    )> {
        let mut parsed_url = Url::parse(url)?;
        let _scheme = validate_http_scheme(parsed_url.scheme())?;
        let max_response_bytes = parse_max_response_bytes(&parsed_url)?;
        let allow_private_ips = parse_allow_private_ips(&parsed_url)?;

        let mut request_headers: Vec<(String, String)> = Vec::new();
        let mut has_internal_params = false;
        for (key, value) in parsed_url.query_pairs() {
            if is_internal_upstream_param(&key) {
                has_internal_params = true;
            }
            if key == "_headers" {
                for header in value.split(';') {
                    let header = header.trim();
                    if header.is_empty() {
                        continue;
                    }
                    let (k, v) = header.split_once('=').unwrap_or((header, ""));
                    request_headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
        }

        if has_internal_params && let Some(raw_query) = parsed_url.query() {
            let stripped = strip_internal_query_params(raw_query);
            parsed_url.set_query(stripped.as_deref());
        }
        let outgoing_url = parsed_url;

        if !request_headers
            .iter()
            .any(|(key, _)| key.eq_ignore_ascii_case("user-agent"))
        {
            let package_name = env!("CARGO_PKG_NAME");
            let version = env!("CARGO_PKG_VERSION");
            let os = std::env::consts::OS;
            let arch = std::env::consts::ARCH;
            let user_agent = format!("{package_name}/{version} ({os}; {arch})");
            request_headers.push(("User-Agent".to_string(), user_agent));
        }

        let mut header_map = HeaderMap::new();
        request_headers.iter().try_for_each(|(key, value)| {
            let header_name = HeaderName::from_bytes(key.as_bytes())
                .map_err(|error| Error::conversion(format!("MalformedHeaders: {error}")))?;
            let mut header_value = HeaderValue::from_str(value)
                .map_err(|error| Error::conversion(format!("MalformedHeaders: {error}")))?;
            if is_sensitive_header(key) {
                header_value.set_sensitive(true);
            }
            header_map.append(header_name, header_value);
            Ok::<(), Error>(())
        })?;

        let client_cell = if allow_private_ips {
            &SHARED_PRIVATE_HTTP_CLIENT
        } else {
            &SHARED_HTTP_CLIENT
        };
        let client = client_cell
            .as_ref()
            .map_err(|error| Error::io(error.clone()))?;

        let response =
            send_with_redirects(client, outgoing_url, header_map, allow_private_ips).await?;
        if let Some(content_len) = response.content_length()
            && content_len > max_response_bytes
        {
            return Err(Error::io(format!(
                "HTTP response exceeds maximum allowed size of {max_response_bytes} bytes"
            )));
        }

        let file_name = sanitize_url_file_name(response.url().path());
        let response_headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .map(|(key, value)| {
                (
                    key.as_str().to_string(),
                    value.to_str().unwrap_or_default().to_string(),
                )
            })
            .collect();
        let content_type = response_headers
            .iter()
            .find(|(key, _value)| key.eq_ignore_ascii_case("content-type"))
            .map_or_default(|(_key, value)| value.split(';').next().unwrap_or_default())
            .to_string();

        let file_path = temp_dir.join(file_name);
        write_bounded_response(response, &file_path, max_response_bytes).await?;

        let file_type = Self::file_type(&content_type, &file_path).await?;
        Ok((request_headers, file_path, file_type, response_headers))
    }

    async fn file_type(content_type: &str, file_path: &Path) -> Result<&'static FileType> {
        let content_type = content_type.trim().to_ascii_lowercase();
        if !["text/plain", "application/octet-stream"].contains(&content_type.as_str()) {
            let file_types = FileType::from_media_type(content_type);
            if let Some(file_type) = file_types.first() {
                return Ok(file_type);
            }
        }
        sniff_file_type_async(file_path.to_path_buf()).await
    }
}

fn is_polars_connection(connection: &dyn Connection) -> bool {
    let scheme = connection
        .url()
        .split_once(':')
        .map_or_default(|(scheme, _)| scheme);
    matches!(
        scheme.to_ascii_lowercase().as_str(),
        "arrow"
            | "avro"
            | "csv"
            | "delimited"
            | "excel"
            | "fwf"
            | "json"
            | "jsonl"
            | "ods"
            | "orc"
            | "parquet"
            | "polars"
            | "tsv"
            | "xml"
            | "yaml"
    )
}

async fn create_header_tables(
    connection: &mut Box<dyn Connection>,
    request_headers: &[(String, String)],
    response_headers: &[(String, String)],
) -> Result<()> {
    if !is_polars_connection(connection.as_ref()) {
        return Ok(());
    }

    let existing_tables: HashSet<String> = match connection.metadata().await {
        Ok(metadata) => metadata
            .catalogs()
            .flat_map(rsql_driver::Catalog::schemas)
            .flat_map(rsql_driver::Schema::tables)
            .map(|t| t.name().to_ascii_lowercase())
            .collect(),
        Err(_) => HashSet::new(),
    };

    if !request_headers.is_empty() && !existing_tables.contains("request_headers") {
        let request_header_sql = create_table_sql("request_headers", request_headers);
        connection.execute_refs(&request_header_sql, &[]).await?;
    }
    if !response_headers.is_empty() && !existing_tables.contains("response_headers") {
        let response_header_sql = create_table_sql("response_headers", response_headers);
        connection.execute_refs(&response_header_sql, &[]).await?;
    }
    Ok(())
}

fn create_table_sql(table_name: &str, headers: &[(String, String)]) -> String {
    let safe_table_name: String = table_name
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    let values = headers
        .iter()
        .map(|(key, value)| {
            let key = key.replace('\'', "''").to_ascii_lowercase();
            let value = value.replace('\'', "''");
            format!("('{key}', '{value}')")
        })
        .collect::<Vec<String>>()
        .join(", ");
    format!(
        "CREATE TABLE IF NOT EXISTS \"{safe_table_name}\" AS SELECT column_0 AS \"header\", column_1 AS \"value\" FROM (VALUES {values})"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::Driver as _;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn test_driver_metadata() {
        assert_eq!(Driver.identifier(), "https");
        let ft = FileType::from_media_type("text/csv")
            .first()
            .expect("CSV file type");
        assert!(!Driver.supports_file_type(ft));
    }

    #[test]
    fn test_create_table_sql_sanitizes_and_escapes() {
        let headers = vec![
            ("X-Test'Key".to_string(), "val'ue".to_string()),
            ("Set-Cookie".to_string(), "***".to_string()),
            ("Set-Cookie".to_string(), "***".to_string()),
        ];
        let sql = create_table_sql("req_headers;DROP", &headers);
        assert!(sql.starts_with("CREATE TABLE IF NOT EXISTS \"req_headersDROP\" AS "));
        assert!(sql.contains("('x-test''key', 'val''ue')"));
        assert!(sql.contains("FROM (VALUES "));
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic on mismatch"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_file_type_from_content_type_and_fallback() -> Result<()> {
        let dir = TempDir::new()?;
        let csv_path = dir.path().join("sample.csv");
        std::fs::write(&csv_path, "a,b\n1,2\n")?;

        let detected = Driver::file_type("text/csv", &csv_path).await?;
        assert!(detected.media_types().contains(&"text/csv"));

        let unknown = Driver::file_type("application/x-rsql-unknown", &csv_path).await?;
        assert_eq!(unknown, sniff_file_type_async(csv_path.clone()).await?);
        let fallback = Driver::file_type("application/octet-stream", &csv_path).await?;
        assert_ne!(fallback.extensions(), [] as [&str; 0]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_ssrf_blocks_private_and_imds_by_default() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/data.csv"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/csv")
                    .set_body_string("id\n1\n"),
            )
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("temp dir");
        // Localhost / loopback blocked by default
        let err = Driver::retrieve_file(&format!("{}/data.csv", server.uri()), dir.path())
            .await
            .expect_err("loopback should be blocked without allow_private_ips");
        assert!(err.to_string().contains("allow_private_ips"));

        // IMDS link-local IP blocked by default
        let imds_err = Driver::retrieve_file(
            "http://169.254.169.254/latest/meta-data/iam/security-credentials/",
            dir.path(),
        )
        .await
        .expect_err("IMDS should be blocked");
        assert!(imds_err.to_string().contains("private or reserved IP"));

        // Localhost domain blocked by default
        assert!(
            Driver::retrieve_file("http://localhost:8080/data.csv", dir.path())
                .await
                .is_err()
        );

        // https Driver rejects plain http:// scheme
        let scheme_err = Driver
            .connect(&format!("{}/data.csv?allow_private_ips=true", server.uri()))
            .await
            .expect_err("https driver must reject http://");
        assert!(scheme_err.to_string().contains("expected 'https'"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_https_headers_fallback_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/octet-stream")
                    .append_header("x-dup", "one")
                    .append_header("x-dup", "two")
                    .set_body_string("id,name\n1,a\n"),
            )
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("temp dir");
        let url = format!(
            "{}/?_headers=X-Custom=val;User-Agent=custom&allow_private_ips=true",
            server.uri()
        );
        let (req_headers, file_path, _ft, resp_headers) = Driver::retrieve_file(&url, dir.path())
            .await
            .expect("retrieve file");
        assert!(
            req_headers
                .iter()
                .any(|(k, v)| k == "X-Custom" && v == "val")
        );
        assert!(
            req_headers
                .iter()
                .any(|(k, v)| k == "User-Agent" && v == "custom")
        );
        assert!(file_path.ends_with("response"));
        // Repeated response headers are preserved
        let dup_vals: Vec<&str> = resp_headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("x-dup"))
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(dup_vals, vec!["one", "two"]);

        // Malformed header error
        let bad_url = format!(
            "{}/?_headers=Bad%20Header=val&allow_private_ips=true",
            server.uri()
        );
        assert!(Driver::retrieve_file(&bad_url, dir.path()).await.is_err());

        // Unregistered file type -> connect_http returns Err
        let unreg = format!("{}/?allow_private_ips=true", server.uri());
        assert!(connect_http(&unreg).await.is_err());

        // Existing destination file -> File::create_new error
        assert!(Driver::retrieve_file(&url, dir.path()).await.is_err());

        // Unreachable host -> reqwest send error
        let fresh_dir = TempDir::new().expect("fresh dir");
        assert!(
            Driver::retrieve_file(
                "http://127.0.0.1:1/file.csv?allow_private_ips=true",
                fresh_dir.path()
            )
            .await
            .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_headers_not_leaked_to_query_and_presigned_query_preserved() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/data.csv"))
            .and(wiremock::matchers::header(
                "Authorization",
                "Bearer super-secret==",
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/csv")
                    .set_body_string("id,name\n1,a\n"),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/missing.csv"))
            .respond_with(ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("temp dir");
        let url = format!(
            "{}/data.csv?foo=a%20b&_headers=Authorization=Bearer%20super-secret==;X-Trace=123&max_decompressed_bytes=4096&allow_private_ips=true",
            server.uri()
        );
        let (req_headers, _, _, _) = Driver::retrieve_file(&url, dir.path())
            .await
            .expect("retrieve file");

        // Verify raw `%20` encoding is preserved verbatim and internal params are stripped
        let requests = server.received_requests().await.expect("received requests");
        assert_eq!(requests.len(), 1);
        let received_query = requests[0].url.query().unwrap_or_default();
        assert_eq!(received_query, "foo=a%20b");
        assert!(!received_query.contains("super-secret"));
        assert!(!received_query.contains("Authorization"));
        assert!(!received_query.contains("max_decompressed_bytes"));
        assert!(!received_query.contains("allow_private_ips"));

        // Sensitive headers must be redacted before storage in SQL tables
        let redacted = redact_headers(&req_headers);
        assert!(
            redacted
                .iter()
                .any(|(k, v)| k == "Authorization" && v == REDACTED_VALUE)
        );
        assert!(redacted.iter().any(|(k, v)| k == "X-Trace" && v == "123"));

        // Delegated query strips _headers, allow_private_ips, and sensitive params
        let filtered = filter_delegated_query(&format!(
            "{}/data.csv?has_header=true&token=secret&allow_private_ips=true&_headers=Authorization=Bearer%20tok",
            server.uri()
        ));
        assert_eq!(filtered.as_deref(), Some("has_header=true"));

        // HTTP 404 must fail instead of saving error HTML as a dataset
        let missing_url = format!("{}/missing.csv?allow_private_ips=true", server.uri());
        assert!(
            Driver::retrieve_file(&missing_url, dir.path())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn empty_header_maps_do_not_create_tables() {
        let mut connection: Box<dyn Connection> = Box::new(rsql_driver::MockConnection::new());
        create_header_tables(&mut connection, &[], &[])
            .await
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_reqwest_errors_redact_url_secrets_and_enforce_size_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/auth.csv"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/big.csv"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/csv")
                    .set_body_string("0123456789abcdef"),
            )
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("temp dir");
        let host_port = server
            .uri()
            .strip_prefix("http://")
            .expect("http mock server")
            .to_string();

        // 401 error must redact embedded password and sensitive query params
        let auth_url = format!(
            "http://alice:SuperSecretPw@{host_port}/auth.csv?api_key=TopSecretKey&x=1&allow_private_ips=true"
        );
        let auth_err = Driver::retrieve_file(&auth_url, dir.path())
            .await
            .expect_err("expected 401 error");
        let auth_msg = auth_err.to_string();
        assert!(!auth_msg.contains("SuperSecretPw"), "leaked pw: {auth_msg}");
        assert!(
            !auth_msg.contains("TopSecretKey"),
            "leaked api_key: {auth_msg}"
        );
        assert!(auth_msg.contains("***"), "expected redaction: {auth_msg}");

        // Connection error must redact embedded password and sensitive query params
        let bad_conn_url =
            "http://bob:ConnSecret@127.0.0.1:1/file.csv?token=TokSecret&allow_private_ips=true";
        let conn_err = Driver::retrieve_file(bad_conn_url, dir.path())
            .await
            .expect_err("expected connection error");
        let conn_msg = conn_err.to_string();
        assert!(!conn_msg.contains("ConnSecret"), "leaked pw: {conn_msg}");
        assert!(!conn_msg.contains("TokSecret"), "leaked token: {conn_msg}");

        // Response exceeding max_response_bytes is rejected
        let over_url = format!(
            "{}/big.csv?max_response_bytes=10&allow_private_ips=true",
            server.uri()
        );
        let over_err = Driver::retrieve_file(&over_url, dir.path())
            .await
            .expect_err("expected size limit error");
        assert!(
            over_err
                .to_string()
                .contains("exceeds maximum allowed size")
        );

        // Exact response size is allowed
        let ok_dir = TempDir::new().expect("ok dir");
        let exact_url = format!(
            "{}/big.csv?max_response_bytes=16&allow_private_ips=true",
            server.uri()
        );
        let (_, path, _, _) = Driver::retrieve_file(&exact_url, ok_dir.path())
            .await
            .expect("exact limit should succeed");
        assert_eq!(
            std::fs::read_to_string(path).expect("read"),
            "0123456789abcdef"
        );

        // Invalid max_response_bytes values return InvalidUrl
        let zero_url = format!(
            "{}/big.csv?max_response_bytes=0&allow_private_ips=true",
            server.uri()
        );
        assert!(Driver::retrieve_file(&zero_url, dir.path()).await.is_err());
        let bad_limit = format!(
            "{}/big.csv?max_response_bytes=abc&allow_private_ips=true",
            server.uri()
        );
        assert!(Driver::retrieve_file(&bad_limit, dir.path()).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_cross_origin_redirect_strips_sensitive_headers_and_updates_filename() {
        let origin_a = MockServer::start().await;
        let origin_b = MockServer::start().await;

        let target_url = format!("{}/final%20target.csv", origin_b.uri());
        Mock::given(method("GET"))
            .and(path("/start"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", target_url))
            .mount(&origin_a)
            .await;
        Mock::given(method("GET"))
            .and(path("/final%20target.csv"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/csv")
                    .set_body_string("id,name\n1,alice\n"),
            )
            .mount(&origin_b)
            .await;

        let dir = TempDir::new().expect("temp dir");
        let url = format!(
            "{}/start?_headers=Authorization=Bearer%20secret;X-Api-Key=key123;X-Auth-Token=tok456;Cookie=sid=xyz;X-Trace=keep-me&allow_private_ips=true",
            origin_a.uri()
        );
        let (_req_headers, file_path, _ft, _resp_headers) = Driver::retrieve_file(&url, dir.path())
            .await
            .expect("cross-origin redirect should succeed after stripping sensitive headers");
        // Filename derived from final redirected percent-decoded URL
        assert_eq!(
            file_path.file_name().and_then(|s| s.to_str()),
            Some("final target.csv")
        );
        assert_eq!(
            std::fs::read_to_string(&file_path).expect("read downloaded csv"),
            "id,name\n1,alice\n"
        );

        let a_reqs = origin_a
            .received_requests()
            .await
            .expect("origin_a requests");
        assert_eq!(a_reqs.len(), 1);
        assert!(a_reqs[0].headers.contains_key("authorization"));
        assert!(a_reqs[0].headers.contains_key("x-api-key"));
        assert!(a_reqs[0].headers.contains_key("x-auth-token"));
        assert!(a_reqs[0].headers.contains_key("cookie"));
        assert!(a_reqs[0].headers.contains_key("x-trace"));

        let b_reqs = origin_b
            .received_requests()
            .await
            .expect("origin_b requests");
        assert_eq!(b_reqs.len(), 1);
        assert!(!b_reqs[0].headers.contains_key("authorization"));
        assert!(!b_reqs[0].headers.contains_key("x-api-key"));
        assert!(!b_reqs[0].headers.contains_key("x-auth-token"));
        assert!(!b_reqs[0].headers.contains_key("cookie"));
        assert_eq!(
            b_reqs[0]
                .headers
                .get("x-trace")
                .and_then(|v| v.to_str().ok()),
            Some("keep-me")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_same_origin_redirect_preserves_headers_and_rejects_excessive_redirects() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/old.csv"))
            .respond_with(ResponseTemplate::new(307).insert_header("location", "/new.csv"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/new.csv"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/csv")
                    .set_body_string("id\n42\n"),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/loop.csv"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/loop.csv"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/missing-loc.csv"))
            .respond_with(ResponseTemplate::new(302))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/bad-scheme.csv"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", "file:///etc/passwd"),
            )
            .mount(&server)
            .await;

        // Same-origin relative redirect preserves custom sensitive headers
        let dir = TempDir::new().expect("temp dir");
        let same_origin_url = format!(
            "{}/old.csv?_headers=X-Api-Key=same-origin-key&allow_private_ips=true",
            server.uri()
        );
        let (_req, file_path, _ft, _resp) = Driver::retrieve_file(&same_origin_url, dir.path())
            .await
            .expect("same-origin redirect succeeds");
        assert_eq!(
            std::fs::read_to_string(&file_path).expect("read csv"),
            "id\n42\n"
        );
        let reqs = server.received_requests().await.expect("requests");
        assert_eq!(reqs.len(), 2);
        assert_eq!(
            reqs[1]
                .headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok()),
            Some("same-origin-key")
        );

        // Excessive redirects fail cleanly after MAX_REDIRECTS
        let loop_dir = TempDir::new().expect("loop dir");
        let loop_url = format!("{}/loop.csv?allow_private_ips=true", server.uri());
        let loop_err = Driver::retrieve_file(&loop_url, loop_dir.path())
            .await
            .expect_err("redirect loop must fail");
        assert!(loop_err.to_string().contains("Too many HTTP redirects"));

        // Missing Location header fails cleanly
        let missing_loc_url = format!("{}/missing-loc.csv?allow_private_ips=true", server.uri());
        assert!(
            Driver::retrieve_file(&missing_loc_url, loop_dir.path())
                .await
                .is_err()
        );

        // Non-HTTP redirect target fails cleanly
        let bad_scheme_url = format!("{}/bad-scheme.csv?allow_private_ips=true", server.uri());
        assert!(
            Driver::retrieve_file(&bad_scheme_url, loop_dir.path())
                .await
                .is_err()
        );
    }

    #[test]
    fn test_redirect_target_rejects_https_downgrade_and_non_http_schemes() {
        let secure_url = Url::parse("https://example.com/dir/data.csv").expect("valid https url");
        let downgrade = resolve_redirect_target(&secure_url, "http://example.com/data.csv")
            .expect_err("https -> http downgrade must be rejected");
        assert!(downgrade.to_string().contains("downgrade"));

        assert!(resolve_redirect_target(&secure_url, "http://other.example.com/data.csv").is_err());
        assert!(resolve_redirect_target(&secure_url, "ftp://example.com/data.csv").is_err());
        assert!(resolve_redirect_target(&secure_url, "file:///etc/passwd").is_err());

        let relative =
            resolve_redirect_target(&secure_url, "../next.csv").expect("relative redirect allowed");
        assert_eq!(relative.as_str(), "https://example.com/next.csv");

        let plain_url = Url::parse("http://example.com/data.csv").expect("valid http url");
        let upgrade = resolve_redirect_target(&plain_url, "https://example.com/data.csv")
            .expect("http -> https upgrade allowed");
        assert_eq!(upgrade.as_str(), "https://example.com/data.csv");

        // Trailing-dot localhost and over-cap/duplicate byte limits (HIGH-5, HIGH-6)
        assert!(
            validate_request_host(&Url::parse("http://localhost./a.csv").unwrap(), false).is_err()
        );
        assert!(
            validate_request_host(&Url::parse("http://sub.localhost./a.csv").unwrap(), false)
                .is_err()
        );
        let huge = Url::parse(&format!(
            "https://example.com/a.csv?max_response_bytes={}",
            u64::MAX
        ))
        .unwrap();
        assert!(parse_max_response_bytes(&huge).is_err());
        let dup =
            Url::parse("https://example.com/a.csv?max_response_bytes=8192&max_response_bytes=1024")
                .unwrap();
        assert_eq!(parse_max_response_bytes(&dup).unwrap(), 1024);
    }
}
