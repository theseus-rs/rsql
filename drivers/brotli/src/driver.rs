use brotli::reader::StandardAlloc;
use brotli::{BrotliDecompressStream, BrotliResult, BrotliState};
use file_type::FileType;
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
use std::io::{self, BufReader, BufWriter, Read, Write as _};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tracing::debug;
use url::Url;

const IO_BUFFER_BYTES: usize = 128 * 1024;

/// Streaming RFC 7932 Brotli decoder with Large Window Brotli (`window_bits > 24`) disabled,
/// capping the decoder ringbuffer at 16 MiB instead of the 1 GiB large-window maximum.
struct StrictBrotliDecoder<R: Read> {
    input: R,
    input_buffer: Vec<u8>,
    input_offset: usize,
    input_len: usize,
    total_out: usize,
    state: BrotliState<StandardAlloc, StandardAlloc, StandardAlloc>,
    done: bool,
}

impl<R: Read> StrictBrotliDecoder<R> {
    fn new(input: R, buffer_size: usize) -> Self {
        Self {
            input,
            input_buffer: vec![0u8; buffer_size.max(4096)],
            input_offset: 0,
            input_len: 0,
            total_out: 0,
            state: BrotliState::new_strict(
                StandardAlloc::default(),
                StandardAlloc::default(),
                StandardAlloc::default(),
            ),
            done: false,
        }
    }
}

impl<R: Read> Read for StrictBrotliDecoder<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.done {
            if self.input_offset < self.input_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Trailing data after Brotli stream",
                ));
            }
            return Ok(0);
        }

        let mut output_offset: usize = 0;
        let mut avail_out = buf.len();
        let mut avail_in = self.input_len.saturating_sub(self.input_offset);

        while output_offset == 0 {
            let input_slice = self.input_buffer.get(..self.input_len).unwrap_or_default();
            match BrotliDecompressStream(
                &mut avail_in,
                &mut self.input_offset,
                input_slice,
                &mut avail_out,
                &mut output_offset,
                buf,
                &mut self.total_out,
                &mut self.state,
            ) {
                BrotliResult::NeedsMoreInput => {
                    if output_offset > 0 {
                        return Ok(output_offset);
                    }
                    let remaining = self.input_len.saturating_sub(self.input_offset);
                    if remaining == 0 {
                        self.input_offset = 0;
                        self.input_len = 0;
                    } else if self.input_offset > 0 {
                        self.input_buffer
                            .copy_within(self.input_offset..self.input_len, 0);
                        self.input_offset = 0;
                        self.input_len = remaining;
                    }
                    let read_buf = self
                        .input_buffer
                        .get_mut(self.input_len..)
                        .unwrap_or_default();
                    if read_buf.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Brotli input buffer full without progress",
                        ));
                    }
                    let bytes_read = self.input.read(read_buf)?;
                    if bytes_read == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "Truncated Brotli stream",
                        ));
                    }
                    self.input_len = self.input_len.saturating_add(bytes_read);
                    avail_in = self.input_len.saturating_sub(self.input_offset);
                }
                BrotliResult::NeedsMoreOutput => {
                    break;
                }
                BrotliResult::ResultSuccess => {
                    self.done = true;
                    if output_offset == 0 && self.input_offset < self.input_len {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "Trailing data after Brotli stream",
                        ));
                    }
                    return Ok(output_offset);
                }
                BrotliResult::ResultFailure => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Invalid Brotli data",
                    ));
                }
            }
        }

        Ok(output_offset)
    }
}

/// Driver for Brotli compressed files.
#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "brotli"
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
        file_type.extensions().contains(&"br")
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
            .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case("br"))
        {
            decompressed_file_name(file, "data")
        } else {
            sanitize_temp_file_name(&raw_name.to_string_lossy(), "data")
        };
        let file_name = temp_dir.join(output_name);

        let file = open_regular_file(file)?;
        let reader = BufReader::with_capacity(IO_BUFFER_BYTES, file);
        let mut decoder = StrictBrotliDecoder::new(reader, IO_BUFFER_BYTES);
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
        assert_eq!(driver.identifier(), "brotli");
        assert!(!driver.supports_file_type(FileType::from_bytes(b"")));

        let dir = TempDir::new().unwrap();
        let limit = rsql_driver::DEFAULT_MAX_DECOMPRESSED_BYTES;
        assert!(Driver::decompress_file(&PathBuf::from("/"), dir.path(), limit).is_err());
        assert!(
            Driver::decompress_file(&dir.path().join("missing.csv.br"), dir.path(), limit).is_err()
        );

        let corrupt = dir.path().join("corrupt.csv.br");
        std::fs::write(&corrupt, b"not valid brotli bytes").expect("write corrupt file");
        assert!(Driver::decompress_file(&corrupt, dir.path(), limit).is_err());
        let blocking_dir = TempDir::new().unwrap();
        create_dir_all(blocking_dir.path().join("corrupt.csv")).expect("blocking dir");
        assert!(Driver::decompress_file(&corrupt, blocking_dir.path(), limit).is_err());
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
        let output =
            Driver::decompress_file(&without_extension, blocking_dir.path(), limit).unwrap();
        assert_eq!(output, blocking_dir.path().join("data"));
        assert_eq!(std::fs::read(output).unwrap(), [0, 1, 2, 3]);

        let unknown_url = Url::from_file_path(&unknown)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "brotli://", 1);
        assert!(driver.connect(&unknown_url).await.is_err());
    }

    #[test]
    fn test_large_window_brotli_rejected_and_standard_accepted() {
        let dir = TempDir::new().expect("tempdir");
        let limit = rsql_driver::DEFAULT_MAX_DECOMPRESSED_BYTES;
        let payload = b"id,name\n1,Alice\n2,Bob\n";

        // Standard RFC 7932 stream (window_bits = 22 <= 24) decompresses cleanly.
        let mut std_encoder = brotli::CompressorWriter::new(Vec::new(), 4096, 1, 22);
        std_encoder.write_all(payload).expect("compress standard");
        let std_bytes = std_encoder.into_inner();
        let std_path = dir.path().join("standard.csv.br");
        std::fs::write(&std_path, &std_bytes).expect("write standard");
        let std_out_dir = TempDir::new().expect("tempdir");
        let out_path =
            Driver::decompress_file(&std_path, std_out_dir.path(), limit).expect("decompress std");
        assert_eq!(std::fs::read(out_path).expect("read std"), payload);

        // Large-window Brotli stream (window_bits = 25 > 24, WBITS header 0x11) must be rejected
        // by our strict decoder even though default `brotli::Decompressor::new` accepts it.
        let params = brotli::enc::BrotliEncoderParams {
            large_window: true,
            lgwin: 25,
            quality: 1,
            ..Default::default()
        };
        let mut lw_encoder = brotli::CompressorWriter::with_params(Vec::new(), 4096, &params);
        lw_encoder.write_all(payload).expect("compress lw");
        let lw_bytes = lw_encoder.into_inner();

        // Confirm the crafted payload genuinely decodes with the default large-window decoder.
        let mut default_out = Vec::new();
        brotli::Decompressor::new(io::Cursor::new(&lw_bytes), 4096)
            .read_to_end(&mut default_out)
            .expect("default decoder accepts large-window stream");
        assert_eq!(default_out, payload);

        // Strict decoder used by Driver::decompress_file must reject it immediately.
        let lw_path = dir.path().join("large_window.csv.br");
        std::fs::write(&lw_path, &lw_bytes).expect("write lw");
        let lw_out_dir = TempDir::new().expect("tempdir");
        assert!(
            Driver::decompress_file(&lw_path, lw_out_dir.path(), limit).is_err(),
            "large-window Brotli stream (window_bits > 24) must be rejected"
        );

        // Also reject a minimal window_bits = 30 (1 GiB) Large Window Brotli header (`0x11 0xde`).
        let w30_path = dir.path().join("window30.csv.br");
        std::fs::write(&w30_path, [0x11u8, 0xdeu8]).expect("write w30");
        let w30_out_dir = TempDir::new().expect("tempdir");
        assert!(
            Driver::decompress_file(&w30_path, w30_out_dir.path(), limit).is_err(),
            "window_bits=30 Large Window Brotli stream must be rejected"
        );
    }
}
