use calamine::{Data, Range, Reader};
use file_type::FileType;
use polars::datatypes::{Float64Type, Int64Type, PlSmallStr};
use polars::frame::DataFrame;
use polars::prelude::{
    BooleanChunkedBuilder, ChunkedBuilder, Column, IntoLazy, IntoSeries, PrimitiveChunkedBuilder,
    StringChunkedBuilder,
};
use polars::series::Series;
use polars_sql::SQLContext;
use rsql_driver::Error::{ConversionError, IoError};
use rsql_driver::{Result, TypedDriver, UrlExtension};
use rsql_driver_polars::Connection;
use std::collections::HashMap;
use url::Url;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "excel"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let query_parameters: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();

        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
        let has_header = query_parameters
            .get("has_header")
            .is_none_or(|value| value == "true");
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

        // Validate optional legacy query parameters for compatibility.
        if let Some(infer_schema_length) = query_parameters.get("infer_schema_length") {
            let _length = infer_schema_length
                .parse::<usize>()
                .map_err(|error| ConversionError(error.to_string()))?;
        }

        let base_table_name = rsql_driver_polars::get_table_name(&file_name)?;

        #[cfg(not(target_family = "wasm"))]
        let tables = tokio::task::spawn_blocking(move || {
            load_workbook_tables(
                &file_name,
                &base_table_name,
                has_header,
                skip_rows,
                skip_rows_after_header,
            )
        })
        .await
        .map_err(|error| IoError(error.to_string()))??;

        #[cfg(target_family = "wasm")]
        let tables = load_workbook_tables(
            &file_name,
            &base_table_name,
            has_header,
            skip_rows,
            skip_rows_after_header,
        )?;

        let context = SQLContext::new();
        for (table_name, data_frame) in tables {
            context.register(table_name.as_str(), data_frame.lazy());
        }

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type
            .media_types()
            .contains(&"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet")
    }
}

rsql_driver::impl_dyn_driver!(Driver);

fn load_workbook_tables(
    file_name: &str,
    base_table_name: &str,
    has_header: bool,
    skip_rows: usize,
    skip_rows_after_header: usize,
) -> Result<Vec<(String, DataFrame)>> {
    #[cfg(not(target_family = "wasm"))]
    let mut sheets =
        calamine::open_workbook_auto(file_name).map_err(|error| IoError(error.to_string()))?;
    #[cfg(target_family = "wasm")]
    let mut sheets = {
        let data = std::fs::read(file_name)?;
        calamine::open_workbook_auto_from_rs(std::io::Cursor::new(data))
            .map_err(|error| IoError(error.to_string()))?
    };

    let sheet_names = sheets.sheet_names();
    let mut tables = Vec::with_capacity(sheet_names.len());

    for sheet_name in &sheet_names {
        let range = sheets
            .worksheet_range(sheet_name)
            .map_err(|error| IoError(error.to_string()))?;
        let data_frame = range_to_dataframe(&range, has_header, skip_rows, skip_rows_after_header)?;

        let table_name = if sheet_names.len() > 1 {
            let sheet_table_suffix: String = sheet_name
                .chars()
                .map(|character| {
                    if character.is_alphanumeric() {
                        character
                    } else {
                        '_'
                    }
                })
                .collect();
            format!("{base_table_name}__{sheet_table_suffix}")
        } else {
            base_table_name.to_string()
        };
        tables.push((table_name, data_frame));
    }

    Ok(tables)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InferredColumnType {
    Empty,
    Bool,
    Int,
    Float,
    String,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "i64::MIN (-2^63) is exactly representable in f64"
)]
const MIN_I64_F64: f64 = i64::MIN as f64;
const MAX_I64_EXCLUSIVE_F64: f64 = -MIN_I64_F64;

fn is_exact_i64(float: f64) -> bool {
    float.is_finite()
        && float.fract() == 0.0
        && (MIN_I64_F64..MAX_I64_EXCLUSIVE_F64).contains(&float)
}

impl InferredColumnType {
    fn observe(self, cell: &Data) -> Self {
        match cell {
            Data::Empty => self,
            Data::Bool(_) => match self {
                Self::Empty | Self::Bool => Self::Bool,
                Self::Int | Self::Float | Self::String => Self::String,
            },
            Data::Int(_) => match self {
                Self::Empty | Self::Int => Self::Int,
                Self::Float => Self::Float,
                Self::Bool | Self::String => Self::String,
            },
            Data::Float(float) => {
                if is_exact_i64(*float) {
                    match self {
                        Self::Empty | Self::Int => Self::Int,
                        Self::Float => Self::Float,
                        Self::Bool | Self::String => Self::String,
                    }
                } else {
                    match self {
                        Self::Empty | Self::Int | Self::Float => Self::Float,
                        Self::Bool | Self::String => Self::String,
                    }
                }
            }
            _ => Self::String,
        }
    }
}

fn range_to_dataframe(
    range: &Range<Data>,
    has_header: bool,
    skip_rows: usize,
    skip_rows_after_header: usize,
) -> Result<DataFrame> {
    let (height, width) = range.get_size();
    let mut header_iter = range.rows().skip(skip_rows);
    let headers: Vec<String> = if has_header {
        let header_row = header_iter
            .next()
            .ok_or_else(|| ConversionError("No header row found".to_string()))?;
        header_row.iter().map(ToString::to_string).collect()
    } else {
        (0..width).map(column_name).collect()
    };

    if headers.is_empty() {
        return Ok(DataFrame::empty());
    }

    let data_start = skip_rows + usize::from(has_header) + skip_rows_after_header;
    let row_count = height.saturating_sub(data_start);
    let col_count = headers.len();

    // Pass 1: infer each column's tightest compatible type over the in-memory range slice.
    let mut inferred = vec![InferredColumnType::Empty; col_count];
    for row in range.rows().skip(data_start) {
        for (col_idx, cell) in row.iter().enumerate().take(col_count) {
            if let Some(col_type) = inferred.get_mut(col_idx) {
                *col_type = col_type.observe(cell);
            }
        }
    }

    // Pass 2: build typed Polars columns directly without any JSON round-trip.
    let mut columns = Vec::with_capacity(col_count);
    for (col_idx, (header, col_type)) in headers.into_iter().zip(inferred).enumerate() {
        let name = PlSmallStr::from(header);
        let series = build_column_series(name, col_type, col_idx, data_start, row_count, range);
        columns.push(Column::from(series));
    }

    DataFrame::new_infer_height(columns).map_err(|error| IoError(error.to_string()))
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "whole-number spreadsheet float cells within i64 bounds are converted to i64"
)]
#[expect(
    clippy::cast_precision_loss,
    reason = "integer spreadsheet cells in mixed int/float columns are promoted to f64"
)]
fn build_column_series(
    name: PlSmallStr,
    col_type: InferredColumnType,
    col_idx: usize,
    data_start: usize,
    row_count: usize,
    range: &Range<Data>,
) -> Series {
    match col_type {
        InferredColumnType::Empty => Series::new_null(name, row_count),
        InferredColumnType::Bool => {
            let mut builder = BooleanChunkedBuilder::new(name, row_count);
            for row in range.rows().skip(data_start) {
                match row.get(col_idx) {
                    Some(Data::Bool(value)) => builder.append_value(*value),
                    _ => builder.append_null(),
                }
            }
            builder.finish().into_series()
        }
        InferredColumnType::Int => {
            let mut builder = PrimitiveChunkedBuilder::<Int64Type>::new(name, row_count);
            for row in range.rows().skip(data_start) {
                match row.get(col_idx) {
                    Some(Data::Int(value)) => builder.append_value(*value),
                    Some(Data::Float(value)) => builder.append_value(*value as i64),
                    _ => builder.append_null(),
                }
            }
            builder.finish().into_series()
        }
        InferredColumnType::Float => {
            let mut builder = PrimitiveChunkedBuilder::<Float64Type>::new(name, row_count);
            for row in range.rows().skip(data_start) {
                match row.get(col_idx) {
                    Some(Data::Float(value)) => builder.append_value(*value),
                    Some(Data::Int(value)) => builder.append_value(*value as f64),
                    _ => builder.append_null(),
                }
            }
            builder.finish().into_series()
        }
        InferredColumnType::String => {
            let mut builder = StringChunkedBuilder::new(name, row_count);
            for row in range.rows().skip(data_start) {
                match row.get(col_idx) {
                    None | Some(Data::Empty) => builder.append_null(),
                    Some(Data::String(value)) => builder.append_value(value.as_str()),
                    Some(Data::Bool(value)) => {
                        builder.append_value(if *value { "true" } else { "false" });
                    }
                    Some(Data::Float(value)) if is_exact_i64(*value) => {
                        builder.append_value((*value as i64).to_string());
                    }
                    Some(other) => builder.append_value(other.to_string()),
                }
            }
            builder.finish().into_series()
        }
    }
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
    use calamine::{CellErrorType, ExcelDateTime, ExcelDateTimeType};
    use polars::datatypes::DataType;
    use rsql_driver::{ConnectionExt, QueryResultExt, Value};
    use rsql_driver_test_utils::dataset_url;

    fn excel_file_url(path: &std::path::Path) -> String {
        Url::from_file_path(path)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "excel://", 1)
    }

    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn push_u16_le(buf: &mut Vec<u8>, value: u16) {
        buf.push(u8::try_from(value & 0xFF).expect("low byte"));
        buf.push(u8::try_from(value >> 8).expect("high byte"));
    }

    fn push_u32_le(buf: &mut Vec<u8>, value: u32) {
        buf.push(u8::try_from(value & 0xFF).expect("byte 0"));
        buf.push(u8::try_from((value >> 8) & 0xFF).expect("byte 1"));
        buf.push(u8::try_from((value >> 16) & 0xFF).expect("byte 2"));
        buf.push(u8::try_from(value >> 24).expect("byte 3"));
    }

    fn build_uncompressed_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut central_dir = Vec::new();
        for &(name, data) in entries {
            let offset = u32::try_from(out.len()).expect("offset fits u32");
            let crc = crc32(data);
            let size = u32::try_from(data.len()).expect("size fits u32");
            let name_len = u16::try_from(name.len()).expect("name len fits u16");

            push_u32_le(&mut out, 0x0403_4b50);
            push_u16_le(&mut out, 20);
            push_u16_le(&mut out, 0);
            push_u16_le(&mut out, 0);
            push_u16_le(&mut out, 0);
            push_u16_le(&mut out, 0);
            push_u32_le(&mut out, crc);
            push_u32_le(&mut out, size);
            push_u32_le(&mut out, size);
            push_u16_le(&mut out, name_len);
            push_u16_le(&mut out, 0);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);

            push_u32_le(&mut central_dir, 0x0201_4b50);
            push_u16_le(&mut central_dir, 20);
            push_u16_le(&mut central_dir, 20);
            push_u16_le(&mut central_dir, 0);
            push_u16_le(&mut central_dir, 0);
            push_u16_le(&mut central_dir, 0);
            push_u16_le(&mut central_dir, 0);
            push_u32_le(&mut central_dir, crc);
            push_u32_le(&mut central_dir, size);
            push_u32_le(&mut central_dir, size);
            push_u16_le(&mut central_dir, name_len);
            push_u16_le(&mut central_dir, 0);
            push_u16_le(&mut central_dir, 0);
            push_u16_le(&mut central_dir, 0);
            push_u16_le(&mut central_dir, 0);
            push_u32_le(&mut central_dir, 0);
            push_u32_le(&mut central_dir, offset);
            central_dir.extend_from_slice(name.as_bytes());
        }
        let cd_offset = u32::try_from(out.len()).expect("cd offset fits u32");
        let cd_size = u32::try_from(central_dir.len()).expect("cd size fits u32");
        let count = u16::try_from(entries.len()).expect("count fits u16");
        out.extend_from_slice(&central_dir);
        push_u32_le(&mut out, 0x0605_4b50);
        push_u16_le(&mut out, 0);
        push_u16_le(&mut out, 0);
        push_u16_le(&mut out, count);
        push_u16_le(&mut out, count);
        push_u32_le(&mut out, cd_size);
        push_u32_le(&mut out, cd_offset);
        push_u16_le(&mut out, 0);
        out
    }

    fn write_multi_sheet_xlsx(path: &std::path::Path) {
        let content_types = r#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#;
        let rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#;
        let workbook = r#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Sheet 1" sheetId="1" r:id="rId1"/>
    <sheet name="Data-2" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#;
        let wb_rels = r#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
</Relationships>"#;
        let sheet1 = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>id</t></is></c></row>
    <row r="2"><c r="A2"><v>10</v></c></row>
  </sheetData>
</worksheet>"#;
        let sheet2 = r#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">
  <sheetData>
    <row r="1"><c r="A1" t="inlineStr"><is><t>val</t></is></c></row>
    <row r="2"><c r="A2"><v>20</v></c></row>
  </sheetData>
</worksheet>"#;
        let bytes = build_uncompressed_zip(&[
            ("[Content_Types].xml", content_types.as_bytes()),
            ("_rels/.rels", rels.as_bytes()),
            ("xl/workbook.xml", workbook.as_bytes()),
            ("xl/_rels/workbook.xml.rels", wb_rels.as_bytes()),
            ("xl/worksheets/sheet1.xml", sheet1.as_bytes()),
            ("xl/worksheets/sheet2.xml", sheet2.as_bytes()),
        ]);
        std::fs::write(path, bytes).expect("write xlsx");
    }

    #[test]
    fn test_driver_metadata_and_file_type() {
        let driver = Driver;
        let plain_text = FileType::from_bytes(b"hello world");
        assert_eq!(TypedDriver::identifier(&driver), "excel");
        assert_eq!(rsql_driver::Driver::identifier(&driver), "excel");
        let xlsx_types = FileType::from_media_type(
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        );
        assert_ne!(xlsx_types.len(), 0);
        assert!(
            xlsx_types
                .iter()
                .any(|ft| TypedDriver::supports_file_type(&driver, ft))
        );
        assert!(!TypedDriver::supports_file_type(&driver, plain_text));
        assert!(!rsql_driver::Driver::supports_file_type(
            &driver, plain_text
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_connect_single_and_multi_sheet_and_params() {
        let base_url = dataset_url("excel", "users.xlsx");
        let driver = Driver;

        let url_with_params = format!(
            "{base_url}?has_header=true&skip_rows=0&skip_rows_after_header=0&infer_schema_length=50"
        );
        let mut conn = rsql_driver::Driver::connect(&driver, &url_with_params)
            .await
            .expect("connect");
        assert!(conn.url().contains("infer_schema_length=50"));
        let mut res = conn
            .query("SELECT id, name FROM users ORDER BY id", &[])
            .await
            .expect("query");
        let row = res
            .next()
            .await
            .expect("row")
            .expect("some")
            .to_owned_values()
            .expect("owned");
        assert_eq!(
            row,
            vec![Value::I64(1), Value::String("John Doe".to_string())]
        );
        drop(res);
        conn.close().await.expect("close");

        let url_no_header = format!(
            "{base_url}?has_header=false&infer_schema_length=0&skip_rows=1&skip_rows_after_header=0"
        );
        let mut conn2 = rsql_driver::Driver::connect(&driver, &url_no_header)
            .await
            .expect("no header");
        assert!(conn2.url().contains("has_header=false"));
        let mut res2 = conn2
            .query("SELECT A, B FROM users", &[])
            .await
            .expect("q2");
        assert!(res2.next().await.expect("r1").is_some());
        drop(res2);
        conn2.close().await.expect("close2");

        let tmp = std::env::temp_dir().join(format!("rsql_multi_{}.xlsx", std::process::id()));
        write_multi_sheet_xlsx(&tmp);
        let multi_url = excel_file_url(&tmp);
        let mut mconn = rsql_driver::Driver::connect(&driver, &multi_url)
            .await
            .expect("multi connect");
        let stem = tmp.file_stem().expect("stem").to_string_lossy();
        let mut r1 = mconn
            .query(&format!("SELECT id FROM {stem}__Sheet_1"), &[])
            .await
            .expect("sheet1");
        assert_eq!(
            r1.next()
                .await
                .expect("s1")
                .expect("row")
                .to_owned_values()
                .expect("vals"),
            vec![Value::I64(10)]
        );
        drop(r1);
        let mut r2 = mconn
            .query(&format!("SELECT val FROM {stem}__Data_2"), &[])
            .await
            .expect("sheet2");
        assert_eq!(
            r2.next()
                .await
                .expect("s2")
                .expect("row")
                .to_owned_values()
                .expect("vals"),
            vec![Value::I64(20)]
        );
        drop(r2);
        mconn.close().await.expect("close multi");
        drop(std::fs::remove_file(&tmp));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_connect_errors() {
        let base_url = dataset_url("excel", "users.xlsx");
        let driver = Driver;
        assert!(
            rsql_driver::Driver::connect(&driver, "not a url")
                .await
                .is_err()
        );
        assert!(
            rsql_driver::Driver::connect(&driver, &format!("{base_url}?skip_rows=abc"))
                .await
                .is_err()
        );
        assert!(
            rsql_driver::Driver::connect(
                &driver,
                &format!("{base_url}?skip_rows_after_header=xyz")
            )
            .await
            .is_err()
        );
        assert!(
            rsql_driver::Driver::connect(&driver, &format!("{base_url}?infer_schema_length=bad"))
                .await
                .is_err()
        );
        assert!(
            rsql_driver::Driver::connect(&driver, "excel:///nonexistent/path/missing.xlsx")
                .await
                .is_err()
        );
    }

    #[test]
    fn test_is_exact_i64_and_column_name() {
        assert!(is_exact_i64(0.0));
        assert!(is_exact_i64(42.0));
        assert!(is_exact_i64(-100.0));
        assert!(is_exact_i64(MIN_I64_F64));
        assert!(!is_exact_i64(MAX_I64_EXCLUSIVE_F64));
        assert!(!is_exact_i64(1.5));
        assert!(!is_exact_i64(f64::NAN));
        assert!(!is_exact_i64(f64::INFINITY));
        assert!(!is_exact_i64(f64::NEG_INFINITY));
        assert!(!is_exact_i64(1e20));

        assert_eq!(column_name(0), "A");
        assert_eq!(column_name(25), "Z");
        assert_eq!(column_name(26), "AA");
        assert_eq!(column_name(27), "AB");
        assert_eq!(column_name(51), "AZ");
        assert_eq!(column_name(52), "BA");
        assert_eq!(column_name(701), "ZZ");
        assert_eq!(column_name(702), "AAA");
    }

    #[test]
    fn test_inferred_column_type_observe_matrix() {
        use InferredColumnType as T;
        let cases = [
            (T::Empty, Data::Empty, T::Empty),
            (T::Int, Data::Empty, T::Int),
            (T::Empty, Data::Bool(true), T::Bool),
            (T::Bool, Data::Bool(false), T::Bool),
            (T::Int, Data::Bool(true), T::String),
            (T::Float, Data::Bool(true), T::String),
            (T::String, Data::Bool(true), T::String),
            (T::Empty, Data::Int(1), T::Int),
            (T::Int, Data::Int(2), T::Int),
            (T::Float, Data::Int(3), T::Float),
            (T::Bool, Data::Int(4), T::String),
            (T::String, Data::Int(5), T::String),
            (T::Empty, Data::Float(10.0), T::Int),
            (T::Int, Data::Float(20.0), T::Int),
            (T::Float, Data::Float(30.0), T::Float),
            (T::Bool, Data::Float(40.0), T::String),
            (T::String, Data::Float(50.0), T::String),
            (T::Empty, Data::Float(1.5), T::Float),
            (T::Int, Data::Float(1.5), T::Float),
            (T::Float, Data::Float(2.5), T::Float),
            (T::Bool, Data::Float(1.5), T::String),
            (T::String, Data::Float(1.5), T::String),
            (T::Empty, Data::String("hi".to_string()), T::String),
            (
                T::Int,
                Data::DateTime(ExcelDateTime::new(
                    45_000.0,
                    ExcelDateTimeType::DateTime,
                    false,
                )),
                T::String,
            ),
            (T::Float, Data::Error(CellErrorType::NA), T::String),
        ];
        for (initial, cell, expected) in cases {
            assert_eq!(initial.observe(&cell), expected);
        }
    }

    #[test]
    fn test_range_to_dataframe_all_types_and_edge_cases() {
        let empty_range: Range<Data> = Range::empty();
        assert!(range_to_dataframe(&empty_range, true, 0, 0).is_err());
        let empty_df = range_to_dataframe(&empty_range, false, 0, 0).expect("empty df");
        assert_eq!(empty_df.width(), 0);

        let mut range: Range<Data> = Range::new((0, 0), (6, 4));
        // Row 0: headers
        range.set_value((0, 0), Data::String("empty_col".to_string()));
        range.set_value((0, 1), Data::String("bool_col".to_string()));
        range.set_value((0, 2), Data::String("int_col".to_string()));
        range.set_value((0, 3), Data::String("float_col".to_string()));
        range.set_value((0, 4), Data::String("str_col".to_string()));

        // Row 1
        range.set_value((1, 1), Data::Bool(true));
        range.set_value((1, 2), Data::Int(10));
        range.set_value((1, 3), Data::Float(1.5));
        range.set_value((1, 4), Data::String("hello".to_string()));

        // Row 2
        range.set_value((2, 1), Data::Bool(false));
        range.set_value((2, 2), Data::Float(20.0));
        range.set_value((2, 3), Data::Int(2));
        range.set_value((2, 4), Data::Bool(true));

        // Row 3 (empty cells for nulls in typed cols, false bool in str col)
        range.set_value((3, 4), Data::Bool(false));

        // Row 4 (exact i64 float in str col)
        range.set_value((4, 4), Data::Float(42.0));

        // Row 5 (non-exact float in str col)
        range.set_value((5, 4), Data::Float(3.25));

        // Row 6 (error cell in str col)
        range.set_value((6, 4), Data::Error(CellErrorType::NA));

        let df = range_to_dataframe(&range, true, 0, 0).expect("df");
        assert_eq!(df.height(), 6);
        assert_eq!(df.width(), 5);
        assert_eq!(df.column("empty_col").expect("c0").dtype(), &DataType::Null);
        assert_eq!(
            df.column("bool_col").expect("c1").dtype(),
            &DataType::Boolean
        );
        assert_eq!(df.column("int_col").expect("c2").dtype(), &DataType::Int64);
        assert_eq!(
            df.column("float_col").expect("c3").dtype(),
            &DataType::Float64
        );
        assert_eq!(df.column("str_col").expect("c4").dtype(), &DataType::String);

        // Verify has_header=false with skip_rows generates A..E columns
        let df_no_header = range_to_dataframe(&range, false, 1, 0).expect("no header df");
        assert_eq!(df_no_header.height(), 6);
        assert_eq!(
            df_no_header.column("A").expect("A").dtype(),
            &DataType::Null
        );
        assert_eq!(
            df_no_header.column("B").expect("B").dtype(),
            &DataType::Boolean
        );
        assert_eq!(
            df_no_header.column("C").expect("C").dtype(),
            &DataType::Int64
        );
        assert_eq!(
            df_no_header.column("D").expect("D").dtype(),
            &DataType::Float64
        );
        assert_eq!(
            df_no_header.column("E").expect("E").dtype(),
            &DataType::String
        );

        // Verify null cell in String column as well
        let mut range2: Range<Data> = Range::new((0, 0), (2, 0));
        range2.set_value((0, 0), Data::String("s".to_string()));
        range2.set_value((1, 0), Data::String("a".to_string()));
        range2.set_value((2, 0), Data::Empty);
        let df2 = range_to_dataframe(&range2, true, 0, 0).expect("df2");
        assert_eq!(df2.column("s").expect("s").null_count(), 1);

        // Verify skip_rows and skip_rows_after_header
        let df_skipped = range_to_dataframe(&range, true, 0, 2).expect("skipped");
        assert_eq!(df_skipped.height(), 4);
    }
}
