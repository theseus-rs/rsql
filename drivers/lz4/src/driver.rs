use file_type::FileType;
use lz4::Decoder;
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
use std::io::{BufRead as _, BufReader, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tracing::debug;
use url::Url;

const IO_BUFFER_BYTES: usize = 128 * 1024;
const MAX_LZ4_FRAMES: usize = 65_536;
const MAX_CONSECUTIVE_EMPTY_FRAMES: usize = 16;

/// Driver for LZ4 compressed files.
#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "lz4"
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
        file_type.extensions().contains(&"lz4")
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
            .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("lz4"))
        {
            decompressed_file_name(file, "data")
        } else {
            sanitize_temp_file_name(&raw_name.to_string_lossy(), "data")
        };
        let file_name = temp_dir.join(output_name);

        let file = open_regular_file(file)?;
        let mut reader = BufReader::with_capacity(IO_BUFFER_BYTES, file);
        let output_file = File::create_new(&file_name)
            .map_err(|error| Error::io(format!("Failed to create output file: {error}")))?;
        let mut writer = BufWriter::with_capacity(IO_BUFFER_BYTES, output_file);

        let mut remaining = max_bytes;
        let mut frames = 0usize;
        let mut consecutive_empty = 0usize;
        loop {
            if frames > 0 {
                let peek = reader
                    .fill_buf()
                    .map_err(|error| Error::io(format!("Failed to read LZ4 file: {error}")))?;
                if peek.is_empty() {
                    break;
                }
            }
            frames += 1;
            if frames > MAX_LZ4_FRAMES {
                return Err(Error::io(format!(
                    "LZ4 file exceeds maximum allowed frame count of {MAX_LZ4_FRAMES}"
                )));
            }
            let mut decoder = Decoder::new(reader)?;
            let written = copy_bounded(&mut decoder, &mut writer, remaining)?;
            if written == 0 {
                consecutive_empty += 1;
                if consecutive_empty > MAX_CONSECUTIVE_EMPTY_FRAMES {
                    return Err(Error::io(format!(
                        "LZ4 file exceeds maximum allowed consecutive empty frames ({MAX_CONSECUTIVE_EMPTY_FRAMES})"
                    )));
                }
            } else {
                consecutive_empty = 0;
            }
            remaining = remaining.saturating_sub(written);
            let (inner_reader, finish_result) = decoder.finish();
            finish_result
                .map_err(|error| Error::io(format!("Corrupt or truncated LZ4 frame: {error}")))?;
            reader = inner_reader;
        }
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
        assert_eq!(driver.identifier(), "lz4");
        assert!(!driver.supports_file_type(FileType::from_bytes(b"")));

        let dir = TempDir::new().unwrap();
        let limit = rsql_driver::DEFAULT_MAX_DECOMPRESSED_BYTES;
        assert!(Driver::decompress_file(&PathBuf::from("/"), dir.path(), limit).is_err());
        assert!(
            Driver::decompress_file(&dir.path().join("missing.csv.lz4"), dir.path(), limit)
                .is_err()
        );

        let corrupt = dir.path().join("corrupt.csv.lz4");
        std::fs::write(&corrupt, b"not valid lz4 bytes").expect("write corrupt file");
        assert!(Driver::decompress_file(&corrupt, dir.path(), limit).is_err());
        let blocking_dir = TempDir::new().unwrap();
        create_dir_all(blocking_dir.path().join("corrupt.csv")).expect("blocking dir");
        assert!(Driver::decompress_file(&corrupt, blocking_dir.path(), limit).is_err());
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
        let without_extension = dir.path().join("data");
        std::fs::copy(&unknown, &without_extension).expect("copy compressed data");
        let output =
            Driver::decompress_file(&without_extension, blocking_dir.path(), limit).unwrap();
        assert_eq!(output, blocking_dir.path().join("data"));
        assert_eq!(std::fs::read(output).unwrap(), [0, 1, 2, 3]);

        let unknown_url = Url::from_file_path(&unknown)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "lz4://", 1);
        assert!(driver.connect(&unknown_url).await.is_err());

        // Multi-frame concatenated LZ4 archive preserves all frames
        let mut multi = Vec::new();
        for chunk in [b"id,name\n".as_slice(), b"1,Alice\n2,Bob\n".as_slice()] {
            let mut enc = lz4::EncoderBuilder::new()
                .build(Vec::new())
                .expect("build lz4");
            enc.write_all(chunk).expect("compress frame");
            let (frame, res) = enc.finish();
            res.expect("finish frame");
            multi.extend_from_slice(&frame);
        }
        let multi_path = dir.path().join("multi.csv.lz4");
        std::fs::write(&multi_path, &multi).expect("write multi");
        let multi_out = TempDir::new().unwrap();
        let out_path = Driver::decompress_file(&multi_path, multi_out.path(), limit)
            .expect("multi frame decompress");
        assert_eq!(
            std::fs::read_to_string(out_path).expect("read multi"),
            "id,name\n1,Alice\n2,Bob\n"
        );

        // Truncated LZ4 frame must return an error instead of silently succeeding
        let truncated_path = dir.path().join("truncated.csv.lz4");
        std::fs::write(&truncated_path, &multi[..multi.len().saturating_sub(2)])
            .expect("write truncated");
        let trunc_out = TempDir::new().unwrap();
        assert!(Driver::decompress_file(&truncated_path, trunc_out.path(), limit).is_err());
    }
}
