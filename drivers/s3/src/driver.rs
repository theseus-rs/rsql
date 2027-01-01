use aws_config::{AppName, Region};
use aws_credential_types::Credentials;
use aws_sdk_s3::Client;
use file_type::FileType;
use rsql_driver::{BoxFuture, Connection, DriverManager, Error, Result, ScopedConnection};
use std::collections::HashMap;
use std::env;
use std::fs::create_dir_all;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tokio::fs::File;
use tokio::io::{AsyncWriteExt, BufWriter};
use tracing::debug;
use url::Url;

const PACKAGE_NAME: &str = env!("CARGO_PKG_NAME");
const WRITE_BUFFER_BYTES: usize = 256 * 1024;

/// Driver that connects to a Simple Storage Service (S3).
#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "s3"
    }

    fn connect<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Connection>>> {
        Box::pin(async move {
            let temp_dir = TempDir::new()?;
            let (file_path, file_type) = Self::retrieve_file(url, temp_dir.path()).await?;
            let file_path = file_path.to_string_lossy().to_string();
            #[cfg(target_os = "windows")]
            let file_path = file_path.replace(':', "%3A").replace('\\', "/");

            debug!("temp_dir: {temp_dir:?}; file_path: {file_path}");
            let driver = DriverManager::get_by_file_type(file_type)?;
            match driver {
                Some(driver) => {
                    let (_url, parameters) = url.split_once('?').unwrap_or((url, ""));
                    let target_url = format!("{}://{file_path}?{parameters}", driver.identifier());
                    let connection = driver.connect(target_url.as_str()).await?;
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
    async fn retrieve_file(url: &str, temp_dir: &Path) -> Result<(PathBuf, &'static FileType)> {
        let parsed_url = Url::parse(url)?;
        let parameters: HashMap<String, String> = parsed_url.query_pairs().into_owned().collect();
        let use_endpoint_url = parameters.contains_key("scheme");
        let path = parsed_url.path().trim_start_matches('/');
        let (bucket, key) = if use_endpoint_url {
            let Some((bucket, key)) = path.split_once('/') else {
                return Err(Error::io("Invalid S3 URL; no bucket".to_string()));
            };
            (bucket, key)
        } else {
            let Some(host) = parsed_url.host_str() else {
                return Err(Error::io("Invalid S3 URL; no bucket (host) ".to_string()));
            };
            (host, path)
        };
        let Some(file_name) = key.split('/').next_back().filter(|name| !name.is_empty()) else {
            return Err(Error::io("Invalid S3 URL; no file".to_string()));
        };

        let sdk_config = aws_config::from_env().load().await;
        let config = Self::client_config(&sdk_config, &parsed_url, &parameters)?;
        let client = Client::from_conf(config);
        let object = client
            .get_object()
            .bucket(bucket)
            .key(key)
            .send()
            .await
            .map_err(|error| Error::io(format!("Error getting object from S3: {error:?}")))?;

        create_dir_all(temp_dir)?;
        let file_path = temp_dir.join(file_name);
        let file = File::create_new(&file_path).await.map_err(Error::io_from)?;
        let mut writer = BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);

        Self::download(object.body, &mut writer).await?;

        let content_type = object
            .content_type
            .as_deref()
            .unwrap_or("application/octet-stream");
        let file_type = Self::file_type(content_type, &file_path)?;
        Ok((file_path, file_type))
    }

    fn client_config(
        sdk_config: &aws_config::SdkConfig,
        parsed_url: &Url,
        parameters: &HashMap<String, String>,
    ) -> Result<aws_sdk_s3::Config> {
        let mut config_builder = aws_sdk_s3::config::Builder::from(sdk_config);

        config_builder.set_app_name(AppName::new(PACKAGE_NAME).ok());
        if let Some(credentials) = Self::credentials(parsed_url, parameters) {
            config_builder = config_builder.credentials_provider(credentials);
        }
        if let Some(region) = Self::region(parameters) {
            config_builder = config_builder.region(region);
        }
        if parameters.contains_key("scheme") {
            let Some(endpoint_url) = Self::endpoint_url(parsed_url, parameters) else {
                return Err(Error::io(
                    "Invalid S3 URL; no endpoint url defined".to_string(),
                ));
            };
            config_builder = config_builder.endpoint_url(endpoint_url.as_str());
        }
        if let Some(force_path_style) = parameters.get("force_path_style") {
            let force_path_style = force_path_style.parse::<bool>().unwrap_or(false);
            config_builder = config_builder.force_path_style(force_path_style);
        }

        Ok(config_builder.build())
    }

    async fn download(
        mut body: aws_sdk_s3::primitives::ByteStream,
        writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    ) -> Result<()> {
        while let Some(bytes) = body.try_next().await.map_err(|error| {
            Error::io(format!("Failed to read from S3 download stream: {error:?}"))
        })? {
            writer.write_all(&bytes).await?;
        }
        writer.flush().await?;

        Ok(())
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

    fn region(parameters: &HashMap<String, String>) -> Option<Region> {
        parameters
            .get("region")
            .map(|region| Region::new(region.clone()))
    }

    fn endpoint_url(parsed_url: &Url, parameters: &HashMap<String, String>) -> Option<String> {
        parsed_url.host_str().map(|host| {
            let port = parsed_url.port().unwrap_or(443);
            let scheme = parameters.get("scheme").map_or("https", String::as_str);
            format!("{scheme}://{host}:{port}")
        })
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
    #[test]
    fn test_driver_metadata_and_helpers() -> Result<()> {
        assert_eq!(Driver.identifier(), "s3");
        let ft = FileType::from_media_type("text/csv")
            .first()
            .expect("CSV file type");
        assert!(!Driver.supports_file_type(ft));

        let parsed = Url::parse(
            "s3://access:secret@localhost:9000/bucket/key.csv?region=us-east-1&scheme=http&session_token=tok",
        )?;
        let params: HashMap<String, String> = parsed.query_pairs().into_owned().collect();

        let creds = Driver::credentials(&parsed, &params);
        assert!(creds.is_some());
        assert_eq!(
            Driver::region(&params).map(|r| r.as_ref().to_string()),
            Some("us-east-1".to_string())
        );
        assert!(Driver::region(&HashMap::new()).is_none());
        assert_eq!(
            Driver::endpoint_url(&parsed, &params),
            Some("http://localhost:9000".to_string())
        );

        let default_port_url = Url::parse("s3://ak:sk@my-bucket/file.csv")?;
        assert_eq!(
            Driver::endpoint_url(&default_port_url, &params),
            Some("http://my-bucket:443".to_string())
        );
        let no_host = Url::parse("s3:///bucket/file.csv")?;
        assert!(Driver::endpoint_url(&no_host, &params).is_none());

        let no_user = Url::parse("s3://bucket/key.csv")?;
        assert!(Driver::credentials(&no_user, &HashMap::new()).is_none());

        let dir = TempDir::new()?;
        let csv_path = dir.path().join("sample.csv");
        std::fs::write(&csv_path, "a,b\n1,2\n")?;
        let ft = Driver::file_type("text/csv", &csv_path)?;
        assert!(ft.media_types().contains(&"text/csv"));
        let unknown = Driver::file_type("application/x-rsql-unknown", &csv_path)?;
        assert_eq!(
            unknown,
            FileType::try_from_file(&csv_path).map_err(Error::io_from)?
        );
        let fallback = Driver::file_type("text/plain", &csv_path)?;
        assert_ne!(fallback.extensions(), [] as [&str; 0]);
        let fallback_octet = Driver::file_type("application/octet-stream", &csv_path)?;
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
        assert!(
            Driver::retrieve_file(
                "s3://ak:sk@127.0.0.1:1/bucket/file.csv?scheme=http&region=us-east-1&force_path_style=true",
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
        let error = Driver::download(body, &mut output).await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("Failed to read from S3 download stream")
        );
        assert_eq!(output, Vec::<u8>::new());
    }

    #[test]
    fn default_bucket_url_inherits_sdk_region() {
        let url = Url::parse("s3://my-bucket/file.csv").expect("url");
        let sdk = aws_config::SdkConfig::builder()
            .region(Region::new("us-west-1"))
            .build();
        let config = Driver::client_config(&sdk, &url, &HashMap::new()).expect("S3 config");
        assert_eq!(config.region(), Some(&Region::new("us-west-1")));
    }
}
