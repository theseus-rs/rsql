use file_type::FileType;
use polars::datatypes::PlSmallStr;
use polars::frame::DataFrame;
use polars::prelude::{Column, IntoLazy, IntoSeries, StringChunkedBuilder};
use polars_sql::SQLContext;
use rsql_driver::{Error, Result, TypedDriver, UrlExtension};
use rsql_driver_polars::Connection;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use url::Url;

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
                s.parse::<u16>()
                    .map_err(|err| Error::conversion(err.to_string()))
            })
            .collect::<Result<Vec<u16>>>()?;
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
                .map_err(|error| Error::io(error.to_string()))??;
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

fn read_fwf(file_name: &str, widths: &[u16], headers: Vec<String>) -> Result<DataFrame> {
    let file = File::open(file_name)?;
    let row_width: usize = widths.iter().map(|&w| usize::from(w)).sum();
    let estimated_rows = file
        .metadata()
        .ok()
        .and_then(|meta| {
            let stride = u64::try_from(row_width.saturating_add(1)).ok()?;
            usize::try_from(meta.len() / stride.max(1)).ok()
        })
        .unwrap_or(0);

    let mut builders: Vec<StringChunkedBuilder> = headers
        .into_iter()
        .map(|header| StringChunkedBuilder::new(PlSmallStr::from(header), estimated_rows))
        .collect();

    let mut reader = BufReader::new(file);
    let mut line = String::with_capacity(row_width + 2);

    loop {
        line.clear();
        let bytes_read = reader.read_line(&mut line)?;
        if bytes_read == 0 {
            break;
        }
        let trimmed_eol = line.strip_suffix('\n').unwrap_or(&line);
        let trimmed_eol = trimmed_eol.strip_suffix('\r').unwrap_or(trimmed_eol);

        let mut start = 0;
        for (builder, &width) in builders.iter_mut().zip(widths) {
            let end = start + usize::from(width);
            let value = trimmed_eol.get(start..end).ok_or_else(|| {
                Error::io(format!(
                    "Fixed-width row is shorter than the configured widths: {trimmed_eol}"
                ))
            })?;
            builder.append_value(value.trim());
            start = end;
        }
    }

    let columns: Vec<Column> = builders
        .into_iter()
        .map(|builder| Column::from(builder.finish().into_series()))
        .collect();

    DataFrame::new_infer_height(columns).map_err(|error| Error::io(error.to_string()))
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
        let mut url = Url::from_file_path(file.path())
            .map_err(|()| Error::io("failed to create file URL".to_string()))?;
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

        // Mismatched headers count
        let mut bad_headers = base.clone();
        bad_headers.set_query(Some("widths=2,2&headers=only_one"));
        assert!(
            rsql_driver::Driver::connect(&Driver, bad_headers.as_str())
                .await
                .is_err()
        );
    }
}
