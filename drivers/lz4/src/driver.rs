use file_type::FileType;
use lz4::Decoder;
use rsql_driver::{
    BoxFuture, Connection, DriverManager, Error, Result, ScopedConnection, UrlExtension,
};
use std::fs::{File, create_dir_all};
use std::io::{self, BufReader, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tracing::debug;
use url::Url;

const IO_BUFFER_BYTES: usize = 128 * 1024;

/// Driver for LZ4 compressed files.
#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "lz4"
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
                    .map_err(|error| Error::io(error.to_string()))??;
            #[cfg(target_family = "wasm")]
            let decompressed = Self::decompress_file(&file, &target_dir)?;

            let file_path = decompressed.to_string_lossy().to_string();
            let file_type = FileType::try_from_file(&file_path)
                .map_err(|error| Error::io(error.to_string()))?;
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
        file_type.extensions().contains(&"lz4")
    }
}

impl Driver {
    fn decompress_file(file: &Path, temp_dir: &Path) -> Result<PathBuf> {
        let Some(file_name) = file.file_name() else {
            return Err(Error::conversion(format!(
                "File name is not a valid path: {}",
                file.display()
            )));
        };

        let mut file_name = PathBuf::from(file_name);
        if let Some(extension) = file_name.extension()
            && extension.to_string_lossy().eq_ignore_ascii_case("lz4")
        {
            file_name.set_extension("");
        }
        create_dir_all(temp_dir)?;
        file_name = temp_dir.join(file_name);

        let file =
            File::open(file).map_err(|error| Error::io(format!("Failed to open file: {error}")))?;
        let reader = BufReader::with_capacity(IO_BUFFER_BYTES, file);
        let mut decoder = Decoder::new(reader)?;
        let output_file = File::create(&file_name)
            .map_err(|error| Error::io(format!("Failed to create output file: {error}")))?;
        let mut writer = BufWriter::with_capacity(IO_BUFFER_BYTES, output_file);

        io::copy(&mut decoder, &mut writer)
            .map_err(|error| Error::io(format!("Failed to decompress data: {error}")))?;
        writer
            .flush()
            .map_err(|error| Error::io(format!("Failed to flush output file: {error}")))?;

        Ok(file_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsql_driver::Driver as _;

    #[tokio::test]
    async fn test_driver_errors_and_helpers() {
        let driver = Driver;
        assert_eq!(driver.identifier(), "lz4");
        assert!(!driver.supports_file_type(FileType::from_bytes(b"")));

        let dir = TempDir::new().unwrap();
        assert!(Driver::decompress_file(&PathBuf::from("/"), dir.path()).is_err());
        assert!(Driver::decompress_file(&dir.path().join("missing.csv.lz4"), dir.path()).is_err());

        let corrupt = dir.path().join("corrupt.csv.lz4");
        std::fs::write(&corrupt, b"not valid lz4 bytes").expect("write corrupt file");
        assert!(Driver::decompress_file(&corrupt, dir.path()).is_err());
        let blocking_dir = TempDir::new().unwrap();
        create_dir_all(blocking_dir.path().join("corrupt.csv")).expect("blocking dir");
        assert!(Driver::decompress_file(&corrupt, blocking_dir.path()).is_err());
        let corrupt_url = Url::from_file_path(&corrupt)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "lz4://", 1);
        assert!(driver.connect(&corrupt_url).await.is_err());

        let mut encoder = lz4::EncoderBuilder::new()
            .build(Vec::new())
            .expect("build lz4");
        encoder.write_all(b"\x00\x01\x02\x03").expect("compress");
        let (compressed, finish_res) = encoder.finish();
        finish_res.expect("finish lz4");
        let unknown = dir.path().join("sample.unknown.lz4");
        std::fs::write(&unknown, compressed).expect("write compressed");
        let unknown_url = Url::from_file_path(&unknown)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "lz4://", 1);
        assert!(driver.connect(&unknown_url).await.is_err());
    }
}
