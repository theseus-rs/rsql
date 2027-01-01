use file_type::FileType;
use futures_util::StreamExt;
use reqwest::header::HeaderMap;
use rsql_driver::{BoxFuture, Connection, DriverManager, Error, Result, ScopedConnection};
use std::collections::HashMap;
use std::fs::create_dir_all;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use tempfile::TempDir;
use tokio::io::{AsyncWriteExt, BufWriter};
use tracing::debug;
use url::Url;

const WRITE_BUFFER_BYTES: usize = 128 * 1024;

#[cfg(all(feature = "tls-rustls-ring", not(target_family = "wasm")))]
#[expect(
    deprecated,
    reason = "tls-rustls-ring explicitly selects the ring crypto provider"
)]
fn install_rustls_ring_provider() {
    let _install_result = rustls::crypto::ring::default_provider().install_default();
}

static SHARED_HTTP_CLIENT: LazyLock<reqwest::Result<reqwest::Client>> = LazyLock::new(|| {
    #[cfg(all(feature = "tls-rustls-ring", not(target_family = "wasm")))]
    install_rustls_ring_provider();
    reqwest::ClientBuilder::new().build()
});

#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "https"
    }

    fn connect<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Connection>>> {
        Box::pin(async move {
            let temp_dir = TempDir::new()?;
            let (request_headers, file_path, file_type, response_headers) =
                Self::retrieve_file(url, temp_dir.path()).await?;
            let file_path = file_path.to_string_lossy().to_string();
            #[cfg(target_os = "windows")]
            let file_path = file_path.replace(':', "%3A").replace('\\', "/");

            debug!("temp_dir: {temp_dir:?}; file_path: {file_path}");
            let driver = DriverManager::get_by_file_type(file_type)?;
            match driver {
                Some(driver) => {
                    let (_url, parameters) = url.split_once('?').unwrap_or((url, ""));
                    let target_url = format!("{}://{file_path}?{parameters}", driver.identifier());
                    let mut connection = driver.connect(target_url.as_str()).await?;
                    create_header_tables(&mut connection, &request_headers, &response_headers)
                        .await?;
                    Ok(Box::new(ScopedConnection::new(connection, temp_dir))
                        as Box<dyn Connection>)
                }
                None => Err(Error::io(format!(
                    "{file_path:?}: {:?}",
                    file_type.media_types()
                ))),
            }
        })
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
        HashMap<String, String>,
        PathBuf,
        &'static FileType,
        HashMap<String, String>,
    )> {
        let mut parsed_url = Url::parse(url)?;
        let file_path = PathBuf::from(parsed_url.path());
        let file_name = file_path.file_name().map_or_else(
            || "response".to_string(),
            |name| name.to_string_lossy().to_string(),
        );

        let mut request_headers: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();
        if let Some(headers) = request_headers.remove("_headers") {
            for header in headers.split(';') {
                let mut parts = header.split('=');
                let key = parts.next().unwrap_or_default().to_string();
                let value = parts.next().unwrap_or_default().to_string();
                request_headers.insert(key, value);
            }
        }

        parsed_url.set_query(None);
        let base_url = parsed_url.to_string();
        let parameters: HashMap<&str, &str> = request_headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let parsed_url = Url::parse_with_params(base_url.as_str(), parameters)?;

        if !request_headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("user-agent"))
        {
            let package_name = env!("CARGO_PKG_NAME");
            let version = env!("CARGO_PKG_VERSION");
            let os = std::env::consts::OS;
            let arch = std::env::consts::ARCH;
            let user_agent = format!("{package_name}/{version} ({os}; {arch})");
            request_headers.insert("User-Agent".to_string(), user_agent);
        }

        let header_map: HeaderMap = (&request_headers)
            .try_into()
            .map_err(|error| Error::conversion(format!("MalformedHeaders: {error}")))?;

        let client = SHARED_HTTP_CLIENT.as_ref().map_err(Error::io_from)?;

        let response = client
            .get(parsed_url.as_str())
            .headers(header_map)
            .send()
            .await
            .map_err(Error::io_from)?;

        let response_headers: HashMap<String, String> = response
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
            .map_or_default(|(_key, value)| value.split(';').next().unwrap_or_default());

        create_dir_all(temp_dir)?;
        let file_path = temp_dir.join(file_name);

        let file = tokio::fs::File::create_new(&file_path)
            .await
            .map_err(Error::io_from)?;
        let mut writer = BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);
        let mut stream = response.bytes_stream();
        while let Some(item) = stream.next().await {
            let item = item.map_err(Error::io_from)?;
            writer.write_all(&item).await.map_err(Error::io_from)?;
        }
        writer.flush().await.map_err(Error::io_from)?;

        let file_type = Self::file_type(content_type, &file_path)?;
        Ok((request_headers, file_path, file_type, response_headers))
    }

    fn file_type(content_type: &str, file_path: &Path) -> Result<&'static FileType> {
        let content_type = content_type.trim().to_ascii_lowercase();
        if !["text/plain", "application/octet-stream"].contains(&content_type.as_str()) {
            let file_types = FileType::from_media_type(content_type);
            if let Some(file_type) = file_types.first() {
                return Ok(file_type);
            }
        }
        let file_type = FileType::try_from_file(file_path).map_err(Error::io_from)?;
        Ok(file_type)
    }
}

async fn create_header_tables(
    connection: &mut Box<dyn Connection>,
    request_headers: &HashMap<String, String>,
    response_headers: &HashMap<String, String>,
) -> Result<()> {
    if !request_headers.is_empty() {
        let request_header_sql = create_table_sql("request_headers", request_headers);
        connection.execute_refs(&request_header_sql, &[]).await?;
    }
    if !response_headers.is_empty() {
        let response_header_sql = create_table_sql("response_headers", response_headers);
        connection.execute_refs(&response_header_sql, &[]).await?;
    }
    Ok(())
}

fn create_table_sql(table_name: &str, headers: &HashMap<String, String>) -> String {
    let safe_table_name: String = table_name
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    let columns = headers
        .iter()
        .map(|(key, value)| {
            let key = key.replace('\'', "''").to_ascii_lowercase();
            let value = value.replace('\'', "''");
            format!("SELECT '{key}' AS \"header\", '{value}' AS \"value\"")
        })
        .collect::<Vec<String>>()
        .join(" UNION ");
    format!("CREATE TABLE \"{safe_table_name}\" AS {columns}")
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
        let mut headers = HashMap::new();
        headers.insert("X-Test'Key".to_string(), "val'ue".to_string());
        let sql = create_table_sql("req_headers;DROP", &headers);
        assert!(sql.starts_with("CREATE TABLE \"req_headersDROP\" AS "));
        assert!(sql.contains("x-test''key"));
        assert!(sql.contains("val''ue"));
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic on mismatch"
    )]
    #[test]
    fn test_file_type_from_content_type_and_fallback() -> Result<()> {
        let dir = TempDir::new()?;
        let csv_path = dir.path().join("sample.csv");
        std::fs::write(&csv_path, "a,b\n1,2\n")?;

        let detected = Driver::file_type("text/csv", &csv_path)?;
        assert!(detected.media_types().contains(&"text/csv"));

        let unknown = Driver::file_type("application/x-rsql-unknown", &csv_path)?;
        assert_eq!(
            unknown,
            FileType::try_from_file(&csv_path).map_err(Error::io_from)?
        );
        let fallback = Driver::file_type("application/octet-stream", &csv_path)?;
        assert_ne!(fallback.extensions(), [] as [&str; 0]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_https_headers_fallback_and_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "application/octet-stream")
                    .set_body_string("id,name\n1,a\n"),
            )
            .mount(&server)
            .await;

        let dir = TempDir::new().expect("temp dir");
        let url = format!("{}/?_headers=X-Custom=val;User-Agent=custom", server.uri());
        let (req_headers, file_path, _ft, resp_headers) = Driver::retrieve_file(&url, dir.path())
            .await
            .expect("retrieve file");
        assert_eq!(req_headers.get("X-Custom").map(String::as_str), Some("val"));
        assert_eq!(
            req_headers.get("User-Agent").map(String::as_str),
            Some("custom")
        );
        assert!(file_path.ends_with("response"));
        assert!(!resp_headers.is_empty());

        // Malformed header error
        let bad_url = format!("{}/?_headers=Bad%20Header=val", server.uri());
        assert!(Driver::retrieve_file(&bad_url, dir.path()).await.is_err());

        // Unregistered file type -> connect returns Err
        let unreg = format!("{}/", server.uri());
        assert!(Driver.connect(&unreg).await.is_err());

        // Existing destination file -> File::create_new error
        assert!(Driver::retrieve_file(&url, dir.path()).await.is_err());

        // Unreachable host -> reqwest send error
        let fresh_dir = TempDir::new().expect("fresh dir");
        assert!(
            Driver::retrieve_file("http://127.0.0.1:1/file.csv", fresh_dir.path())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn empty_header_maps_do_not_create_tables() {
        let mut connection: Box<dyn Connection> = Box::new(rsql_driver::MockConnection::new());
        create_header_tables(&mut connection, &HashMap::new(), &HashMap::new())
            .await
            .unwrap();
    }
}
