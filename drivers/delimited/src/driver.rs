use file_type::FileType;
use polars::prelude::{LazyCsvReader, LazyFileListReader, PlRefPath};
use polars_sql::SQLContext;
use rsql_driver::Error::{ConversionError, IoError};
use rsql_driver::{Result, TypedDriver, UrlExtension};
use rsql_driver_polars::Connection;
use std::collections::HashMap;
use std::fs::File;
use url::Url;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "delimited"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let query_parameters: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();

        // Read Options
        #[cfg(target_os = "windows")]
        let file_name = if parsed_url.has_host() {
            // On Windows, the host is the drive letter and the path is the file path.
            let host = parsed_url
                .host_str()
                .unwrap_or_default()
                .replace("%3A", ":");
            format!("{host}{}", parsed_url.path())
        } else {
            parsed_url.to_file()?.to_string_lossy().to_string()
        };
        #[cfg(not(target_os = "windows"))]
        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();

        // Verify file exists and is readable eagerly in connect().
        let _file = File::open(&file_name)?;

        let has_header = query_parameters
            .get("has_header")
            .is_none_or(|value| value == "true");
        let ignore_errors = query_parameters
            .get("ignore_errors")
            .is_some_and(|value| value == "true");
        let infer_schema_length = match query_parameters.get("infer_schema_length") {
            Some(infer_schema_length) => {
                let length = infer_schema_length
                    .parse::<usize>()
                    .map_err(|error| ConversionError(error.to_string()))?;
                if length == 0 { None } else { Some(length) }
            }
            None => Some(100),
        };
        let skip_rows = query_parameters
            .get("skip_rows")
            .map_or("0", String::as_str)
            .parse::<usize>()
            .map_err(|error| ConversionError(error.to_string()))?;
        let skip_rows_after_header = query_parameters
            .get("skip_rows_after_header")
            .map_or("0", String::as_str)
            .parse::<usize>()
            .map_err(|error| ConversionError(error.to_string()))?;
        let truncate_ragged_lines = query_parameters
            .get("truncate_ragged_lines")
            .is_some_and(|value| value == "true");

        // Parse Options
        let eol = match query_parameters.get("eol") {
            Some(eol) => string_to_ascii_char(eol)?,
            None => b'\n',
        };
        let quote = match query_parameters.get("quote") {
            Some(quote) => Some(string_to_ascii_char(quote)?),
            None => None,
        };
        let separator = match query_parameters.get("separator") {
            Some(separator) => string_to_ascii_char(separator)?,
            None => b',',
        };

        let lazy_frame = LazyCsvReader::new(PlRefPath::new(file_name.as_str()))
            .with_has_header(has_header)
            .with_ignore_errors(ignore_errors)
            .with_infer_schema_length(infer_schema_length)
            .with_skip_rows(skip_rows)
            .with_skip_rows_after_header(skip_rows_after_header)
            .with_eol_char(eol)
            .with_quote_char(quote)
            .with_separator(separator)
            .with_truncate_ragged_lines(truncate_ragged_lines)
            .with_cache(false)
            .with_low_memory(true)
            .with_glob(false)
            .finish()
            .map_err(|error| IoError(error.to_string()))?;

        let table_name = rsql_driver_polars::get_table_name(file_name)?;
        let context = SQLContext::new();
        context.register(table_name.as_str(), lazy_frame);

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, _file_type: &FileType) -> bool {
        false
    }
}

rsql_driver::impl_dyn_driver!(Driver);

fn string_to_ascii_char(value: &str) -> Result<u8> {
    let mut chars = value.chars();
    let Some(ch) = chars.next() else {
        return Err(ConversionError(format!(
            "Invalid character length; expected 1 character: {value}"
        )));
    };
    if chars.next().is_some() {
        return Err(ConversionError(format!(
            "Invalid character length; expected 1 character: {value}"
        )));
    }
    if !ch.is_ascii() {
        return Err(ConversionError(format!("Invalid character: {ch}")));
    }
    u8::try_from(ch).map_err(|error| ConversionError(error.to_string()))
}
