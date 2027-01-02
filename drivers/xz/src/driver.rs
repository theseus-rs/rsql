use file_type::FileType;
use liblzma::read::XzDecoder;
use liblzma::stream::{CONCATENATED, Stream as LzmaStream};
#[cfg(target_family = "wasm")]
use rsql_driver::sniff_file_type;
#[cfg(not(target_family = "wasm"))]
use rsql_driver::sniff_file_type_async;
use rsql_driver::{
    BoxFuture, Connection, DriverManager, Error, Result, ScopedConnection, UrlExtension,
    copy_bounded, decompressed_file_name, file_path_to_url, open_regular_file,
    parse_max_decompressed_bytes, sanitize_temp_file_name, with_decompression_depth,
};
use std::fs::File;
use std::io::{BufReader, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tracing::debug;
use url::Url;

const IO_BUFFER_BYTES: usize = 128 * 1024;
const XZ_MEMLIMIT_BYTES: u64 = 256 * 1024 * 1024;

/// Driver for XZ compressed files.
#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "xz"
    }

    fn connect<'a>(&'a self, url: &'a str) -> BoxFuture<'a, Result<Box<dyn Connection>>> {
        Box::pin(with_decompression_depth(async move {
            let parsed_url = Url::parse(url)?;
            let max_bytes = parse_max_decompressed_bytes(&parsed_url)?;
            let file = parsed_url.to_file()?;

            #[cfg(not(target_family = "wasm"))]
            let (temp_dir, decompressed) = tokio::task::spawn_blocking(move || {
                let temp_dir = TempDir::new()?;
                let decompressed = Self::decompress_file(&file, temp_dir.path(), max_bytes)?;
                Ok::<_, Error>((temp_dir, decompressed))
            })
            .await
            .map_err(Error::io_from)??;
            #[cfg(target_family = "wasm")]
            let (temp_dir, decompressed) = {
                let temp_dir = TempDir::new()?;
                let decompressed = Self::decompress_file(&file, temp_dir.path(), max_bytes)?;
                (temp_dir, decompressed)
            };

            #[cfg(not(target_family = "wasm"))]
            let file_type = sniff_file_type_async(decompressed.clone()).await?;
            #[cfg(target_family = "wasm")]
            let file_type = sniff_file_type(&decompressed)?;

            debug!("temp_dir: {temp_dir:?}; file_path: {decompressed:?}");
            let driver = DriverManager::get_by_file_type(file_type)?;
            match driver {
                Some(driver) => {
                    let target_url = file_path_to_url(
                        driver.identifier(),
                        &decompressed,
                        parsed_url.query().unwrap_or(""),
                    );
                    let connection = driver.connect(target_url.as_str()).await?;
                    Ok(Box::new(ScopedConnection::new(connection, temp_dir))
                        as Box<dyn Connection>)
                }
                None => Err(Error::io(format!(
                    "{}: {:?}",
                    decompressed.display(),
                    file_type.media_types()
                ))),
            }
        }))
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type.extensions().contains(&"xz")
    }
}

impl Driver {
    fn decompress_file(file: &Path, temp_dir: &Path, max_bytes: u64) -> Result<PathBuf> {
        let Some(raw_name) = file.file_name() else {
            return Err(Error::conversion(format!(
                "File name is not a valid path: {}",
                file.display()
            )));
        };

        let output_name = if file
            .extension()
            .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("xz"))
        {
            decompressed_file_name(file, "data")
        } else {
            sanitize_temp_file_name(&raw_name.to_string_lossy(), "data")
        };
        let file_name = temp_dir.join(output_name);

        let file = open_regular_file(file)?;
        let reader = BufReader::with_capacity(IO_BUFFER_BYTES, file);
        let stream = LzmaStream::new_auto_decoder(XZ_MEMLIMIT_BYTES, CONCATENATED)
            .map_err(|error| Error::io(format!("Failed to initialize XZ decoder: {error}")))?;
        let mut decoder = XzDecoder::new_stream(reader, stream);
        let output_file = File::create_new(&file_name)
            .map_err(|error| Error::io(format!("Failed to create output file: {error}")))?;
        let mut writer = BufWriter::with_capacity(IO_BUFFER_BYTES, output_file);

        copy_bounded(&mut decoder, &mut writer, max_bytes)?;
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
    use std::fs::create_dir_all;

    #[tokio::test]
    async fn test_driver_errors_and_helpers() {
        let driver = Driver;
        assert_eq!(driver.identifier(), "xz");
        assert!(!driver.supports_file_type(FileType::from_bytes(b"")));

        let dir = TempDir::new().unwrap();
        let limit = rsql_driver::DEFAULT_MAX_DECOMPRESSED_BYTES;
        assert!(Driver::decompress_file(&PathBuf::from("/"), dir.path(), limit).is_err());
        assert!(
            Driver::decompress_file(&dir.path().join("missing.csv.xz"), dir.path(), limit).is_err()
        );

        let corrupt = dir.path().join("corrupt.csv.xz");
        std::fs::write(&corrupt, b"not valid xz bytes").expect("write corrupt file");
        assert!(Driver::decompress_file(&corrupt, dir.path(), limit).is_err());
        let blocking_dir = TempDir::new().unwrap();
        create_dir_all(blocking_dir.path().join("corrupt.csv")).expect("blocking dir");
        assert!(Driver::decompress_file(&corrupt, blocking_dir.path(), limit).is_err());
        let corrupt_url = Url::from_file_path(&corrupt)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "xz://", 1);
        assert!(driver.connect(&corrupt_url).await.is_err());

        let mut encoder = liblzma::write::XzEncoder::new(Vec::new(), 1);
        encoder.write_all(b"\x00\x01\x02\x03").expect("compress");
        let compressed = encoder.finish().expect("finish xz");
        let unknown = dir.path().join("sample.unknown.xz");
        std::fs::write(&unknown, compressed).expect("write compressed");
        let without_extension = dir.path().join("data");
        std::fs::copy(&unknown, &without_extension).expect("copy compressed data");
        let output =
            Driver::decompress_file(&without_extension, blocking_dir.path(), limit).unwrap();
        assert_eq!(output, blocking_dir.path().join("data"));
        assert_eq!(std::fs::read(output).unwrap(), [0, 1, 2, 3]);

        let unknown_url = Url::from_file_path(&unknown)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "xz://", 1);
        assert!(driver.connect(&unknown_url).await.is_err());

        // Multi-member concatenated xz archive preserves all members
        let mut multi = Vec::new();
        for chunk in [b"id,name\n".as_slice(), b"1,Alice\n2,Bob\n".as_slice()] {
            let mut enc = liblzma::write::XzEncoder::new(Vec::new(), 1);
            enc.write_all(chunk).expect("compress member");
            multi.extend_from_slice(&enc.finish().expect("finish member"));
        }
        let multi_path = dir.path().join("multi.csv.xz");
        std::fs::write(&multi_path, multi).expect("write multi");
        let multi_out = TempDir::new().unwrap();
        let out_path = Driver::decompress_file(&multi_path, multi_out.path(), limit)
            .expect("multi member decompress");
        assert_eq!(
            std::fs::read_to_string(out_path).expect("read multi"),
            "id,name\n1,Alice\n2,Bob\n"
        );
    }
}
