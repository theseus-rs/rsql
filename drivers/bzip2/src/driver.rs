use bzip2::read::MultiBzDecoder;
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
use std::io::{BufReader, BufWriter, Write as _};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use tracing::debug;
use url::Url;

const IO_BUFFER_BYTES: usize = 128 * 1024;

/// Driver for Bzip2 compressed files.
#[derive(Debug)]
pub struct Driver;

impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "bzip2"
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
        file_type
            .extensions()
            .iter()
            .any(|ext| matches!(*ext, "bz2" | "bzip2" | "boz"))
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

        let output_name = if file.extension().is_some_and(|ext| {
            let ext = ext.to_string_lossy();
            ext.eq_ignore_ascii_case("bz2")
                || ext.eq_ignore_ascii_case("bzip2")
                || ext.eq_ignore_ascii_case("boz")
        }) {
            decompressed_file_name(file, "data")
        } else {
            sanitize_temp_file_name(&raw_name.to_string_lossy(), "data")
        };
        let file_name = temp_dir.join(output_name);

        let file = open_regular_file(file)?;
        let reader = BufReader::with_capacity(IO_BUFFER_BYTES, file);
        let mut decoder = MultiBzDecoder::new(reader);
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
        assert_eq!(driver.identifier(), "bzip2");
        assert!(!driver.supports_file_type(FileType::from_bytes(b"")));

        let dir = TempDir::new().unwrap();
        let limit = rsql_driver::DEFAULT_MAX_DECOMPRESSED_BYTES;
        assert!(Driver::decompress_file(&PathBuf::from("/"), dir.path(), limit).is_err());
        assert!(
            Driver::decompress_file(&dir.path().join("missing.csv.bz2"), dir.path(), limit)
                .is_err()
        );

        let corrupt = dir.path().join("corrupt.csv.bz2");
        std::fs::write(&corrupt, b"not valid bzip2 bytes").expect("write corrupt file");
        assert!(Driver::decompress_file(&corrupt, dir.path(), limit).is_err());
        let blocking_dir = TempDir::new().unwrap();
        create_dir_all(blocking_dir.path().join("corrupt.csv")).expect("blocking dir");
        assert!(Driver::decompress_file(&corrupt, blocking_dir.path(), limit).is_err());
        let corrupt_url = Url::from_file_path(&corrupt)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "bzip2://", 1);
        assert!(driver.connect(&corrupt_url).await.is_err());

        let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        encoder.write_all(b"\x00\x01\x02\x03").expect("compress");
        let compressed = encoder.finish().expect("finish bzip2");
        let unknown = dir.path().join("sample.unknown.bz2");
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
            .replacen("file://", "bzip2://", 1);
        assert!(driver.connect(&unknown_url).await.is_err());

        // Multi-member concatenated bzip2 archive preserves all members
        let mut multi = Vec::new();
        for chunk in [b"id,name\n".as_slice(), b"1,Alice\n2,Bob\n".as_slice()] {
            let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
            enc.write_all(chunk).expect("compress member");
            multi.extend_from_slice(&enc.finish().expect("finish member"));
        }
        let multi_path = dir.path().join("multi.csv.bz2");
        std::fs::write(&multi_path, multi).expect("write multi");
        let multi_out = TempDir::new().unwrap();
        let out_path = Driver::decompress_file(&multi_path, multi_out.path(), limit)
            .expect("multi member decompress");
        assert_eq!(
            std::fs::read_to_string(out_path).expect("read multi"),
            "id,name\n1,Alice\n2,Bob\n"
        );
    }

    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic on mismatch"
    )]
    #[tokio::test(flavor = "multi_thread")]
    async fn test_bzip2_and_boz_extensions_open_cleanly() -> Result<()> {
        use rsql_driver::{ConnectionExt, QueryResultExt, RowExt};
        use std::sync::Arc;

        let driver = Driver;
        for ext in ["bz2", "bzip2"] {
            assert!(
                FileType::from_extension(ext)
                    .iter()
                    .any(|ft| driver.supports_file_type(ft)),
                "bzip2 driver must support .{ext}"
            );
        }
        let boz_types = FileType::from_extension("boz");
        if !boz_types.is_empty() {
            assert!(
                boz_types.iter().any(|ft| driver.supports_file_type(ft)),
                "bzip2 driver must support .boz when file_type includes httpd"
            );
        }

        DriverManager::add(Arc::new(Driver))?;
        DriverManager::add(Arc::new(rsql_driver_csv::Driver))?;

        let dir = TempDir::new()?;
        let mut enc = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
        enc.write_all(b"id,name\n1,Alice\n2,Bob\n")?;
        let compressed = enc.finish()?;

        for filename in [
            "people_bzip2.csv.bzip2",
            "people_boz.csv.boz",
            "people_upper.csv.BZIP2",
        ] {
            let path = dir.path().join(filename);
            std::fs::write(&path, &compressed)?;
            if filename.to_ascii_lowercase().ends_with(".bzip2") {
                let sniffed = rsql_driver::sniff_file_type(&path)?;
                assert!(
                    driver.supports_file_type(sniffed),
                    "sniffed .bzip2 file must match bzip2 driver"
                );
            }
            let url = file_path_to_url("bzip2", &path, "");
            let mut conn = driver.connect(&url).await?;
            let table = filename.split('.').next().expect("table name");
            let mut qr = conn
                .query(&format!("SELECT id, name FROM {table} ORDER BY id"), ())
                .await?;
            let r1 = qr.next().await?.expect("row 1");
            assert_eq!(r1.get::<i64>(0)?, 1);
            assert_eq!(r1.get::<&str>(1)?, "Alice");
            let r2 = qr.next().await?.expect("row 2");
            assert_eq!(r2.get::<i64>(0)?, 2);
            assert_eq!(r2.get::<&str>(1)?, "Bob");
            assert!(qr.next().await?.is_none());
            drop(qr);
            conn.close().await?;
        }
        Ok(())
    }
}
