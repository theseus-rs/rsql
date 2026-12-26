use file_type::FileType;
use flate2::read::GzDecoder;
use rsql_driver::Error::{ConversionError, IoError};
use rsql_driver::{BoxFuture, Connection, DriverManager, Result, ScopedConnection, UrlExtension};
use std::fs::{File, create_dir_all};
use std::io::{self, BufReader, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tracing::debug;
use url::Url;

const IO_BUFFER_BYTES: usize = 128 * 1024;

/// Driver for Gzip compressed files. Decompresses off the async runtime using buffered I/O and
/// keeps the temporary directory alive for the full lifetime of the delegated connection.
#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "gzip"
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
                    .map_err(|error| IoError(error.to_string()))??;
            #[cfg(target_family = "wasm")]
            let decompressed = Self::decompress_file(&file, &target_dir)?;

            let file_path = decompressed.to_string_lossy().to_string();
            let file_type =
                FileType::try_from_file(&file_path).map_err(|error| IoError(error.to_string()))?;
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
                None => Err(IoError(format!(
                    "{file_path:?}: {:?}",
                    file_type.media_types()
                ))),
            }
        })
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type.extensions().contains(&"gz")
    }
}

impl Driver {
    fn decompress_file(file: &Path, temp_dir: &Path) -> Result<PathBuf> {
        let Some(file_name) = file.file_name() else {
            return Err(ConversionError(format!(
                "File name is not a valid path: {}",
                file.display()
            )));
        };

        let mut file_name = PathBuf::from(file_name);
        if let Some(extension) = file_name.extension()
            && extension.to_string_lossy().eq_ignore_ascii_case("gz")
        {
            file_name.set_extension("");
        }
        create_dir_all(temp_dir)?;
        file_name = temp_dir.join(file_name);

        let file =
            File::open(file).map_err(|error| IoError(format!("Failed to open file: {error}")))?;
        let reader = BufReader::with_capacity(IO_BUFFER_BYTES, file);
        let mut decoder = GzDecoder::new(reader);
        let output_file = File::create(&file_name)
            .map_err(|error| IoError(format!("Failed to create output file: {error}")))?;
        let mut writer = BufWriter::with_capacity(IO_BUFFER_BYTES, output_file);

        io::copy(&mut decoder, &mut writer)
            .map_err(|error| IoError(format!("Failed to decompress data: {error}")))?;
        writer
            .flush()
            .map_err(|error| IoError(format!("Failed to flush output file: {error}")))?;

        Ok(file_name)
    }
}
