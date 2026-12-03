use async_trait::async_trait;
use calamine::{Data, Range, Reader, open_workbook_auto_from_rs};
use file_type::FileType;
use indexmap::IndexMap;
use polars::io::SerReader;
use polars::prelude::{IntoLazy, JsonReader};
use polars_sql::SQLContext;
use rsql_driver::Error::{ConversionError, IoError};
use rsql_driver::{Result, UrlExtension};
use rsql_driver_polars::Connection;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::io::Cursor;
use std::num::NonZeroUsize;
use url::Url;

#[derive(Debug)]
pub struct Driver;

#[async_trait]
impl rsql_driver::Driver for Driver {
    fn identifier(&self) -> &'static str {
        "excel"
    }

    async fn connect(&self, url: &str) -> Result<Box<dyn rsql_driver::Connection>> {
        let parsed_url = Url::parse(url)?;
        let query_parameters: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();

        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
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
                if length == 0 {
                    None
                } else {
                    NonZeroUsize::new(length)
                }
            }
            None => NonZeroUsize::new(100),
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

        let context = SQLContext::new();
        #[cfg(target_family = "wasm")]
        let data = std::fs::read(&file_name)?;
        #[cfg(not(target_family = "wasm"))]
        let data = tokio::fs::read(&file_name).await?;
        let mut sheets = open_workbook_auto_from_rs(Cursor::new(data))
            .map_err(|error| IoError(error.to_string()))?;
        let sheet_names = sheets.sheet_names();

        for sheet_name in &sheet_names {
            let range = sheets
                .worksheet_range(sheet_name)
                .map_err(|error| IoError(error.to_string()))?;
            let json = range_to_json(&range, has_header, skip_rows, skip_rows_after_header)?;
            let cursor = Cursor::new(json.as_bytes());
            let data_frame = JsonReader::new(cursor)
                .infer_schema_len(infer_schema_length)
                .set_rechunk(true)
                .with_ignore_errors(ignore_errors)
                .finish()
                .map_err(|error| IoError(error.to_string()))?;

            let mut table_name = rsql_driver_polars::get_table_name(file_name.clone())?;
            if sheet_names.len() > 1 {
                let sheet_table_suffix = sheet_name
                    .chars()
                    .map(|character| {
                        if character.is_alphanumeric() {
                            character
                        } else {
                            '_'
                        }
                    })
                    .collect::<String>();
                table_name = format!("{table_name}__{sheet_table_suffix}");
            }
            context.register(table_name.as_str(), data_frame.lazy());
        }

        let connection = Connection::new(url, context).await?;
        Ok(Box::new(connection))
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type
            .media_types()
            .contains(&"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
    }
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "whole-number spreadsheet float cells are converted to i64"
)]
fn range_to_json(
    range: &Range<Data>,
    has_header: bool,
    skip_rows: usize,
    skip_rows_after_header: usize,
) -> Result<String> {
    let (_height, width) = range.get_size();
    let mut rows = range.rows().skip(skip_rows);
    let headers = if has_header {
        let headers = rows
            .next()
            .ok_or_else(|| ConversionError("No header row found".to_string()))?;
        headers
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<String>>()
    } else {
        (0..width).map(column_name).collect()
    };

    let mut json_rows: Vec<Value> = Vec::new();
    for row in rows.skip(skip_rows_after_header) {
        let mut json_row = IndexMap::new();
        for (column, cell) in row.iter().enumerate() {
            let column_name = headers
                .get(column)
                .ok_or_else(|| ConversionError(format!("Column {column} not found in headers")))?;
            let column_value = match cell {
                Data::Bool(boolean) => Value::Bool(*boolean),
                Data::Empty => Value::Null,
                Data::Float(float) => {
                    if float.fract() == 0.0 {
                        json!(*float as i64)
                    } else {
                        json!(float)
                    }
                }
                Data::Int(integer) => json!(integer),
                _ => Value::String(cell.to_string()),
            };
            json_row.insert(column_name, column_value);
        }
        json_rows.push(json!(json_row));
    }
    let json = serde_json::to_string(&json_rows).map_err(|error| IoError(error.to_string()))?;
    Ok(json)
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
