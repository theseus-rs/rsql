use brotli::Decompressor;
use file_type::FileType;
use rsql_driver::{
    BoxFuture, Connection, DriverManager, Error, Result, ScopedConnection, UrlExtension,
};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tracing::debug;
use url::Url;

/// Driver for Brotli compressed files.
#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "brotli"
    }

    fn connect<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Connection>>> {
        Box::pin(async move {
            let temp_dir = TempDir::new()?;
            let parsed_url = Url::parse(url)?;
            let file = parsed_url.to_file()?;
            let target_dir = temp_dir.path().to_path_buf();

            #[cfg(not(target_family = "wasm"))]
            let decompressed =
                tokio::task::spawn_blocking(move || Self::decompress_file(&file, &target_dir))
                    .await
                    .map_err(Error::io_from)??;
            #[cfg(target_family = "wasm")]
            let decompressed = Self::decompress_file(&file, &target_dir)?;

            let file_path = decompressed.to_string_lossy().to_string();
            let file_type = FileType::try_from_file(&file_path).map_err(Error::io_from)?;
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

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type.extensions().contains(&"br")
    }
}

impl Driver {
    fn decompress_file(file: &Path, temp_dir: &Path) -> Result<PathBuf> {
        rsql_driver::decompress_file(file, temp_dir, "br", |reader| {
            Ok(Decompressor::new(reader, 128 * 1024))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::Driver as _;
    use std::fs::create_dir_all;
    use std::io::Write as _;

    #[tokio::test]
    async fn test_driver_errors_and_helpers() {
        let driver = Driver;
        assert_eq!(driver.identifier(), "brotli");
        assert!(!driver.supports_file_type(FileType::from_bytes(b"")));

        let dir = TempDir::new().unwrap();
        assert!(Driver::decompress_file(&PathBuf::from("/"), dir.path()).is_err());
        assert!(Driver::decompress_file(&dir.path().join("missing.csv.br"), dir.path()).is_err());

        let corrupt = dir.path().join("corrupt.csv.br");
        std::fs::write(&corrupt, b"not valid brotli bytes").expect("write corrupt file");
        assert!(Driver::decompress_file(&corrupt, dir.path()).is_err());
        let blocking_dir = TempDir::new().unwrap();
        create_dir_all(blocking_dir.path().join("corrupt.csv")).expect("blocking dir");
        assert!(Driver::decompress_file(&corrupt, blocking_dir.path()).is_err());
        let corrupt_url = Url::from_file_path(&corrupt)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "brotli://", 1);
        assert!(driver.connect(&corrupt_url).await.is_err());

        let mut encoder = brotli::CompressorWriter::new(Vec::new(), 4096, 1, 22);
        encoder.write_all(b"\x00\x01\x02\x03").expect("compress");
        let compressed = encoder.into_inner();
        let unknown = dir.path().join("sample.unknown.br");
        std::fs::write(&unknown, compressed).expect("write compressed");
        let without_extension = dir.path().join("data");
        std::fs::copy(&unknown, &without_extension).expect("copy compressed data");
        let output = Driver::decompress_file(&without_extension, blocking_dir.path()).unwrap();
        assert_eq!(output, blocking_dir.path().join("data"));
        assert_eq!(std::fs::read(output).unwrap(), [0, 1, 2, 3]);

        let unknown_url = Url::from_file_path(&unknown)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "brotli://", 1);
        assert!(driver.connect(&unknown_url).await.is_err());
    }
}
