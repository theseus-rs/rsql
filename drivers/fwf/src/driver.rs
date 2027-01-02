use file_type::FileType;
use polars::datatypes::PlSmallStr;
use polars::frame::DataFrame;
use polars::prelude::{Column, IntoLazy, IntoSeries, StringChunkedBuilder};
use polars_sql::SQLContext;
use rsql_driver::{Error, Result, TypedDriver, UrlExtension, open_regular_file};
use rsql_driver_polars::Connection;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use url::Url;

const MAX_PREALLOCATED_ROWS: usize = 65_536;
const MAX_PREALLOCATED_CELLS: usize = 262_144;
const MAX_FWF_COLUMNS: usize = 4_096;
const MAX_FWF_ROWS: usize = 5_000_000;
const MAX_FWF_CELLS: usize = 5_000_000;
const MAX_FWF_TOTAL_BYTES: usize = 256 * 1024 * 1024;
const MAX_FWF_LINE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "fwf"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let query_parameters: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();

        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
        let widths = query_parameters
            .get("widths")
            .ok_or_else(|| Error::io("widths parameter is required".to_string()))?
            .split(',')
            .map(|s| {
                let width = s
                    .parse::<u16>()
                    .map_err(|err| Error::conversion(err.to_string()))?;
                if width == 0 {
                    return Err(Error::invalid_url("widths values must be greater than 0"));
                }
                Ok(width)
            })
            .collect::<Result<Vec<u16>>>()?;
        if widths.len() > MAX_FWF_COLUMNS {
            return Err(Error::invalid_url(format!(
                "widths column count ({}) exceeds maximum of {MAX_FWF_COLUMNS}",
                widths.len()
            )));
        }
        let headers = if let Some(headers) = query_parameters.get("headers") {
            headers
                .split(',')
                .map(ToString::to_string)
                .collect::<Vec<String>>()
        } else {
            (0..widths.len()).map(column_name).collect::<Vec<String>>()
        };
        if headers.len() != widths.len() {
            return Err(Error::io(
                "Number of headers does not match number of columns".to_string(),
            ));
        }

        let table_name = rsql_driver_polars::get_table_name(&file_name)?;

        #[cfg(not(target_family = "wasm"))]
        let data_frame =
            tokio::task::spawn_blocking(move || read_fwf(&file_name, &widths, headers))
                .await
                .map_err(Error::io_from)??;
        #[cfg(target_family = "wasm")]
        let data_frame = read_fwf(&file_name, &widths, headers)?;

        let context = SQLContext::new();
        context.register(table_name.as_str(), data_frame.lazy());

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        let extensions = file_type.extensions();
        extensions.contains(&"fwf")
    }
}

rsql_driver::impl_dyn_driver!(Driver);

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    line: &mut String,
    max_line_bytes: usize,
) -> Result<usize> {
    line.clear();
    let limit = u64::try_from(max_line_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let bytes_read = reader.by_ref().take(limit).read_line(line)?;
    if bytes_read > max_line_bytes {
        return Err(Error::io(format!(
            "Fixed-width row exceeds maximum allowed line length of {max_line_bytes} bytes"
        )));
    }
    Ok(bytes_read)
}

fn read_fwf(file_name: &str, widths: &[u16], headers: Vec<String>) -> Result<DataFrame> {
    let file = open_regular_file(Path::new(file_name))?;
    let row_width: usize = widths
        .iter()
        .fold(0usize, |acc, &w| acc.saturating_add(usize::from(w)));
    let max_rows_prealloc =
        (MAX_PREALLOCATED_CELLS / widths.len().max(1)).min(MAX_PREALLOCATED_ROWS);
    let estimated_rows = file
        .metadata()
        .ok()
        .and_then(|meta| {
            let stride = u64::try_from(row_width.saturating_add(1)).ok()?;
            usize::try_from(meta.len() / stride.max(1)).ok()
        })
        .unwrap_or(0)
        .min(max_rows_prealloc);

    let mut builders: Vec<StringChunkedBuilder> = headers
        .into_iter()
        .map(|header| StringChunkedBuilder::new(PlSmallStr::from(header), estimated_rows))
        .collect();

    let max_line_bytes = row_width
        .saturating_mul(4)
        .saturating_add(4096)
        .min(MAX_FWF_LINE_BYTES);
    let mut reader = BufReader::new(file);
    let mut line = String::with_capacity(row_width.min(4096) + 2);
    let mut total_rows: usize = 0;
    let mut total_bytes: usize = 0;

    loop {
        let bytes_read = read_line_bounded(&mut reader, &mut line, max_line_bytes)?;
        if bytes_read == 0 {
            break;
        }
        total_rows = total_rows.saturating_add(1);
        if total_rows > MAX_FWF_ROWS {
            return Err(Error::io(format!(
                "Fixed-width file exceeds maximum allowed row count of {MAX_FWF_ROWS}"
            )));
        }
        if total_rows.saturating_mul(widths.len()) > MAX_FWF_CELLS {
            return Err(Error::io(format!(
                "Fixed-width file exceeds maximum allowed cell count of {MAX_FWF_CELLS}"
            )));
        }
        total_bytes = total_bytes.saturating_add(bytes_read);
        if total_bytes > MAX_FWF_TOTAL_BYTES {
            return Err(Error::io(format!(
                "Fixed-width file exceeds maximum allowed size of {MAX_FWF_TOTAL_BYTES} bytes"
            )));
        }
        let trimmed_eol = line.strip_suffix('\n').unwrap_or(&line);
        let trimmed_eol = trimmed_eol.strip_suffix('\r').unwrap_or(trimmed_eol);

        let mut chars = trimmed_eol.char_indices();
        let mut byte_start = 0usize;
        for (builder, &width) in builders.iter_mut().zip(widths) {
            let width_usize = usize::from(width);
            let mut count = 0usize;
            let mut byte_end = byte_start;
            while count < width_usize {
                if let Some((idx, ch)) = chars.next() {
                    byte_end = idx + ch.len_utf8();
                    count += 1;
                } else {
                    return Err(Error::io(format!(
                        "Fixed-width row {total_rows} is shorter than the configured widths"
                    )));
                }
            }
            let value = trimmed_eol.get(byte_start..byte_end).ok_or_else(|| {
                Error::io(format!(
                    "Fixed-width row {total_rows} is shorter than the configured widths"
                ))
            })?;
            builder.append_value(value.trim());
            byte_start = byte_end;
        }
    }

    let columns: Vec<Column> = builders
        .into_iter()
        .map(|builder| Column::from(builder.finish().into_series()))
        .collect();

    DataFrame::new_infer_height(columns).map_err(Error::io_from)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "column % 26 is always in 0..26 and fits in u8"
)]
/// Generate column names the same as Spreadsheets, A-Z, AA-AZ, BA-BZ, etc.
fn column_name(mut column: usize) -> String {
    let mut name = String::new();
    column += 1;
    while column > 0 {
        column -= 1;
        let value = (column % 26) as u8;
        name.insert(0, char::from(b'A' + value));
        column /= 26;
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )]
    async fn test_short_row_returns_error() -> Result<()> {
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(b"abc\n")?;
        let mut url = Url::from_file_path(file.path()).expect("temporary file URL");
        url.set_query(Some("widths=2,2"));

        let result = rsql_driver::Driver::connect(&Driver, url.as_str()).await;
        assert!(matches!(
            result.map_err(Error::into_kind),
            Err(rsql_driver::ErrorKind::IoError(message)) if message.contains("shorter")
        ));
        Ok(())
    }

    #[tokio::test]
    async fn test_missing_widths_invalid_widths_and_mismatched_headers() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(b"abcd\n").unwrap();
        let base = Url::from_file_path(file.path()).unwrap();

        // Missing widths
        assert!(
            rsql_driver::Driver::connect(&Driver, base.as_str())
                .await
                .is_err()
        );

        // Invalid widths
        let mut bad_widths = base.clone();
        bad_widths.set_query(Some("widths=2,x"));
        assert!(
            rsql_driver::Driver::connect(&Driver, bad_widths.as_str())
                .await
                .is_err()
        );

        // Zero width rejected
        let mut zero_widths = base.clone();
        zero_widths.set_query(Some("widths=0,2"));
        assert!(
            rsql_driver::Driver::connect(&Driver, zero_widths.as_str())
                .await
                .is_err()
        );

        // Mismatched headers count
        let mut bad_headers = base.clone();
        bad_headers.set_query(Some("widths=2,2&headers=only_one"));
        assert!(
            rsql_driver::Driver::connect(&Driver, bad_headers.as_str())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    #[expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )]
    async fn test_utf8_character_width_slicing() -> Result<()> {
        use rsql_driver::{ConnectionExt, QueryResultExt, RowExt};
        let mut file = tempfile::NamedTempFile::new()?;
        // "éa" (2 chars, 3 bytes) + "日本" (2 chars, 6 bytes)
        file.write_all("éa日本\n".as_bytes())?;
        let mut url = Url::from_file_path(file.path())
            .map_err(|()| Error::io("failed to create file URL".to_string()))?;
        url.set_query(Some("widths=2,2&headers=first,second"));
        let table = rsql_driver_polars::get_table_name(file.path().to_string_lossy().as_ref())?;
        let mut conn = rsql_driver::Driver::connect(&Driver, url.as_str()).await?;
        let mut qr = conn
            .query(&format!("SELECT first, second FROM \"{table}\""), ())
            .await?;
        let row = qr
            .next()
            .await?
            .ok_or_else(|| Error::io("expected row".to_string()))?;
        assert_eq!(row.get::<&str>(0)?, "éa");
        assert_eq!(row.get::<&str>(1)?, "日本");
        drop(qr);
        conn.close().await?;
        Ok(())
    }
}
