use file_type::FileType;
use indexmap::IndexMap;
use polars::datatypes::{Float64Type, Int64Type, PlSmallStr};
use polars::frame::DataFrame;
use polars::io::SerReader;
use polars::prelude::{
    BooleanChunkedBuilder, ChunkedBuilder, Column, IntoLazy, IntoSeries, JsonReader, NamedFrom,
    PrimitiveChunkedBuilder, StringChunkedBuilder, StructChunked,
};
use polars::series::Series;
use polars_sql::SQLContext;
use quick_xml::Reader;
use quick_xml::events::Event;
use rsql_driver::Error::{ConversionError, IoError};
use rsql_driver::{Result, TypedDriver, UrlExtension};
use rsql_driver_polars::Connection;
use serde_json::{Map, Number, Value, json};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Cursor};
use std::num::NonZeroUsize;
use url::Url;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "xml"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let query_parameters: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();

        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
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
        let table_name = rsql_driver_polars::get_table_name(&file_name)?;

        #[cfg(not(target_family = "wasm"))]
        let data_frame = tokio::task::spawn_blocking(move || {
            read_xml_dataframe(&file_name, infer_schema_length, ignore_errors)
        })
        .await
        .map_err(|error| IoError(error.to_string()))??;
        #[cfg(target_family = "wasm")]
        let data_frame = read_xml_dataframe(&file_name, infer_schema_length, ignore_errors)?;

        let context = SQLContext::new();
        context.register(table_name.as_str(), data_frame.lazy());

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type.media_types().contains(&"text/xml")
    }
}

rsql_driver::impl_dyn_driver!(Driver);

fn read_xml_dataframe(
    file_name: &str,
    infer_schema_length: Option<NonZeroUsize>,
    ignore_errors: bool,
) -> Result<DataFrame> {
    let file = File::open(file_name)?;
    let reader = Reader::from_reader(BufReader::new(file));
    let value = xml_reader_to_json(reader)?;

    if let Some(df) = value_to_dataframe(&value) {
        return Ok(df);
    }

    let json_bytes = serde_json::to_vec(&value).map_err(|error| IoError(error.to_string()))?;
    JsonReader::new(Cursor::new(json_bytes))
        .infer_schema_len(infer_schema_length)
        .with_ignore_errors(ignore_errors)
        .finish()
        .map_err(|error| IoError(error.to_string()))
}

/// Convert XML to JSON so that it can be read by Polars
#[doc(hidden)]
pub fn xml_to_json(xml: &str) -> Result<Value> {
    xml_reader_to_json(Reader::from_str(xml))
}

fn xml_reader_to_json<R: BufRead>(mut reader: Reader<R>) -> Result<Value> {
    reader.config_mut().trim_text(true);
    let mut buffer = Vec::new();
    let mut stack: Vec<(String, IndexMap<String, Value>)> = Vec::new();

    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_owned();
                let mut element = IndexMap::new();
                // Store all attributes as key-value pairs where the name is prefixed with '@'
                for attribute in e.attributes() {
                    match attribute {
                        Ok(attribute) => {
                            let name = attribute.key.as_ref();
                            let value = infer_value(attribute.value.as_ref());
                            element.insert(format!("@{name}"), value);
                        }
                        Err(error) => return Err(IoError(error.to_string())),
                    }
                }
                stack.push((name, element));
            }
            Ok(Event::Text(e)) => {
                if let Some((_, map)) = stack.last_mut()
                    && !e.is_empty()
                {
                    let value = infer_value(&e);
                    map.insert("#text".to_string(), value);
                }
            }
            Ok(Event::End(_)) => {
                if let Some((name, mut attributes)) = stack.pop() {
                    let value = if attributes.len() == 1 && attributes.contains_key("#text") {
                        attributes.shift_remove("#text").unwrap_or(Value::Null)
                    } else if attributes.is_empty() {
                        Value::Null
                    } else {
                        let mut map = Map::with_capacity(attributes.len());
                        for (k, v) in attributes {
                            map.insert(k, v);
                        }
                        Value::Object(map)
                    };

                    if let Some((_, parent_map)) = stack.last_mut() {
                        match parent_map.get_mut(&name) {
                            Some(existing) => {
                                if let Value::Array(arr) = existing {
                                    arr.push(value);
                                } else {
                                    let prev = std::mem::replace(existing, Value::Null);
                                    *existing = Value::Array(vec![prev, value]);
                                }
                            }
                            None => {
                                parent_map.insert(name, value);
                            }
                        }
                    } else {
                        return Ok(json!({ name: value }));
                    }
                }
            }
            Ok(Event::Eof) => break,
            Err(error) => return Err(IoError(error.to_string())),
            _ => (),
        }
        buffer.clear();
    }

    Ok(json!({}))
}

fn infer_value(text: &str) -> Value {
    let text = text.trim();

    if let Ok(v) = text.parse::<u64>() {
        if text.starts_with('0') && text.len() > 1 {
            return Value::String(text.into());
        }
        return Value::Number(Number::from(v));
    }
    if let Ok(v) = text.parse::<f64>() {
        if text.starts_with('0') && !text.starts_with("0.") {
            return Value::String(text.into());
        }
        if let Some(val) = Number::from_f64(v) {
            return Value::Number(val);
        }
    }
    if let Ok(v) = text.parse::<bool>() {
        return Value::Bool(v);
    }

    Value::String(text.into())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JsonColType {
    Empty,
    Bool,
    Int,
    Float,
    String,
}

impl JsonColType {
    fn observe(self, value: &Value) -> Option<Self> {
        match value {
            Value::Null => Some(self),
            Value::Bool(_) => Some(match self {
                Self::Empty | Self::Bool => Self::Bool,
                Self::Int | Self::Float | Self::String => Self::String,
            }),
            Value::Number(num) => {
                if num.as_i64().is_some() {
                    Some(match self {
                        Self::Empty | Self::Int => Self::Int,
                        Self::Float => Self::Float,
                        Self::Bool | Self::String => Self::String,
                    })
                } else if num.as_f64().is_some() {
                    Some(match self {
                        Self::Empty | Self::Int | Self::Float => Self::Float,
                        Self::Bool | Self::String => Self::String,
                    })
                } else {
                    Some(Self::String)
                }
            }
            Value::String(_) => Some(Self::String),
            Value::Array(_) | Value::Object(_) => None,
        }
    }
}

fn value_to_dataframe(value: &Value) -> Option<DataFrame> {
    match value {
        Value::Object(map) => {
            if map.is_empty() {
                return None;
            }
            let mut columns = Vec::with_capacity(map.len());
            for (key, val) in map {
                let series = value_to_single_row_series(PlSmallStr::from(key.as_str()), val)?;
                columns.push(Column::from(series));
            }
            DataFrame::new_infer_height(columns).ok()
        }
        Value::Array(items) => {
            let objects: Option<Vec<&Map<String, Value>>> =
                items.iter().map(Value::as_object).collect();
            let objects = objects?;
            json_objects_to_dataframe(&objects)
        }
        _ => None,
    }
}

fn value_to_single_row_series(name: PlSmallStr, value: &Value) -> Option<Series> {
    match value {
        Value::Null => Some(Series::new_null(name, 1)),
        Value::Bool(v) => Some(Series::new(name, &[*v])),
        Value::Number(num) => {
            if let Some(v) = num.as_i64() {
                Some(Series::new(name, &[v]))
            } else if let Some(v) = num.as_f64() {
                Some(Series::new(name, &[v]))
            } else {
                Some(Series::new(name, &[num.to_string()]))
            }
        }
        Value::String(s) => Some(Series::new(name, &[s.as_str()])),
        Value::Object(map) => {
            if map.is_empty() {
                return None;
            }
            let mut fields = Vec::with_capacity(map.len());
            for (k, v) in map {
                fields.push(value_to_single_row_series(PlSmallStr::from(k.as_str()), v)?);
            }
            StructChunked::from_series(name, 1, fields.iter())
                .ok()
                .map(IntoSeries::into_series)
        }
        Value::Array(items) => {
            if items.is_empty() {
                return None;
            }
            if let Some(objects) = items
                .iter()
                .map(Value::as_object)
                .collect::<Option<Vec<_>>>()
            {
                let df = json_objects_to_dataframe(&objects)?;
                let fields: Vec<Series> = df
                    .columns()
                    .iter()
                    .map(|col| col.as_materialized_series().clone())
                    .collect();
                let struct_series =
                    StructChunked::from_series(PlSmallStr::EMPTY, df.height(), fields.iter())
                        .ok()?
                        .into_series();
                return Some(Series::new(name, &[struct_series]));
            }
            None
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "integer JSON values in mixed int/float columns are promoted to f64"
)]
fn json_objects_to_dataframe(objects: &[&Map<String, Value>]) -> Option<DataFrame> {
    if objects.is_empty() {
        return None;
    }

    let mut col_names: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for obj in objects {
        for key in obj.keys() {
            if seen.insert(key.as_str()) {
                col_names.push(key.as_str());
            }
        }
    }
    if col_names.is_empty() {
        return None;
    }

    let mut col_types = vec![JsonColType::Empty; col_names.len()];
    for obj in objects {
        for (col_idx, &col_name) in col_names.iter().enumerate() {
            if let Some(val) = obj.get(col_name) {
                let updated = col_types.get(col_idx)?.observe(val)?;
                if let Some(slot) = col_types.get_mut(col_idx) {
                    *slot = updated;
                }
            }
        }
    }

    let row_count = objects.len();
    let mut columns = Vec::with_capacity(col_names.len());
    for (&col_name, col_type) in col_names.iter().zip(col_types) {
        let name = PlSmallStr::from(col_name);
        let series = match col_type {
            JsonColType::Empty => Series::new_null(name, row_count),
            JsonColType::Bool => {
                let mut builder = BooleanChunkedBuilder::new(name, row_count);
                for obj in objects {
                    match obj.get(col_name) {
                        Some(Value::Bool(v)) => builder.append_value(*v),
                        _ => builder.append_null(),
                    }
                }
                builder.finish().into_series()
            }
            JsonColType::Int => {
                let mut builder = PrimitiveChunkedBuilder::<Int64Type>::new(name, row_count);
                for obj in objects {
                    match obj.get(col_name).and_then(Value::as_i64) {
                        Some(v) => builder.append_value(v),
                        None => builder.append_null(),
                    }
                }
                builder.finish().into_series()
            }
            JsonColType::Float => {
                let mut builder = PrimitiveChunkedBuilder::<Float64Type>::new(name, row_count);
                for obj in objects {
                    match obj.get(col_name) {
                        Some(Value::Number(num)) => {
                            if let Some(v) = num.as_f64() {
                                builder.append_value(v);
                            } else if let Some(v) = num.as_i64() {
                                builder.append_value(v as f64);
                            } else {
                                builder.append_null();
                            }
                        }
                        _ => builder.append_null(),
                    }
                }
                builder.finish().into_series()
            }
            JsonColType::String => {
                let mut builder = StringChunkedBuilder::new(name, row_count);
                for obj in objects {
                    match obj.get(col_name) {
                        None | Some(Value::Null) => builder.append_null(),
                        Some(Value::String(s)) => builder.append_value(s.as_str()),
                        Some(Value::Bool(v)) => {
                            builder.append_value(if *v { "true" } else { "false" });
                        }
                        Some(Value::Number(num)) => builder.append_value(num.to_string()),
                        Some(other) => builder.append_value(other.to_string()),
                    }
                }
                builder.finish().into_series()
            }
        };
        columns.push(Column::from(series));
    }

    DataFrame::new_infer_height(columns).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use polars::datatypes::DataType;
    use rsql_driver::{ConnectionExt, QueryResultExt};
    use rsql_driver_test_utils::dataset_url;

    #[test]
    fn test_driver_metadata_and_file_type() {
        let driver = Driver;
        let plain_text = FileType::from_bytes(b"hello world");
        assert_eq!(TypedDriver::identifier(&driver), "xml");
        assert_eq!(rsql_driver::Driver::identifier(&driver), "xml");
        let xml_types = FileType::from_media_type("text/xml");
        assert_ne!(xml_types.len(), 0);
        assert!(
            xml_types
                .iter()
                .any(|ft| TypedDriver::supports_file_type(&driver, ft))
        );
        assert!(!TypedDriver::supports_file_type(&driver, plain_text));
        assert!(!rsql_driver::Driver::supports_file_type(
            &driver, plain_text
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_connect_query_params_fallback_and_errors() {
        let driver = Driver;
        let url = dataset_url("xml", "users.xml");

        let unlimited_url = format!("{url}?infer_schema_length=0&ignore_errors=true");
        let mut conn = rsql_driver::Driver::connect(&driver, &unlimited_url)
            .await
            .expect("connect unlimited");
        let mut res = conn.query("SELECT * FROM users", &[]).await.expect("q1");
        assert!(res.next().await.expect("row").is_some());
        drop(res);
        conn.close().await.expect("close");

        let limited_url = format!("{url}?infer_schema_length=10&ignore_errors=false");
        let mut conn2 = rsql_driver::Driver::connect(&driver, &limited_url)
            .await
            .expect("connect limited");
        conn2.close().await.expect("close2");

        // Error cases
        assert!(
            rsql_driver::Driver::connect(&driver, "not a url")
                .await
                .is_err()
        );
        assert!(
            rsql_driver::Driver::connect(&driver, &format!("{url}?infer_schema_length=abc"))
                .await
                .is_err()
        );
        assert!(
            rsql_driver::Driver::connect(&driver, "xml:///nonexistent/path/missing.xml")
                .await
                .is_err()
        );

        // Fallback to JsonReader via nested array-of-objects with nested objects
        let tmp = std::env::temp_dir().join(format!("rsql_xml_nested_{}.xml", std::process::id()));
        let nested_xml =
            "<root><item><child><v>1</v></child></item><item><child><v>2</v></child></item></root>";
        std::fs::write(&tmp, nested_xml).expect("write nested xml");
        let tmp_str = tmp.to_string_lossy().replace('\\', "/");
        let nested_url = if tmp_str.starts_with('/') {
            format!("xml://{tmp_str}")
        } else {
            format!("xml:///{tmp_str}")
        };
        let mut conn3 = rsql_driver::Driver::connect(&driver, &nested_url)
            .await
            .expect("nested connect");
        let stem = tmp.file_stem().expect("stem").to_string_lossy();
        let mut res3 = conn3
            .query(&format!("SELECT * FROM {stem}"), &[])
            .await
            .expect("nested query");
        assert!(res3.next().await.expect("nested row").is_some());
        drop(res3);
        conn3.close().await.expect("close nested");
        drop(std::fs::remove_file(&tmp));

        // Malformed XML file
        let bad = std::env::temp_dir().join(format!("rsql_xml_bad_{}.xml", std::process::id()));
        std::fs::write(&bad, "<root><unclosed></root>").expect("write bad xml");
        let bad_str = bad.to_string_lossy().replace('\\', "/");
        let bad_url = if bad_str.starts_with('/') {
            format!("xml://{bad_str}")
        } else {
            format!("xml:///{bad_str}")
        };
        let err = rsql_driver::Driver::connect(&driver, &bad_url).await;
        drop(std::fs::remove_file(&bad));
        assert!(err.is_err());
    }

    #[test]
    fn test_xml_to_json_edge_cases() {
        // Empty document -> {}
        let empty = xml_to_json("").expect("empty");
        assert_eq!(empty, json!({}));

        // Comments, self-closing, empty tag, 3 repeated sibling elements, leading zeros, bools, floats
        let xml = r#"<?xml version="1.0"?>
            <!-- comment -->
            <root code="007" sci="0e1" neg="-3.5" ok="true" nan="NaN">
                <empty></empty>
                <selfclose/>
                <item>1</item>
                <item>2</item>
                <item>3</item>
            </root>"#;
        let val = xml_to_json(xml).expect("parsed");
        let root = val.get("root").expect("root");
        assert_eq!(root.get("@code"), Some(&Value::String("007".to_string())));
        assert_eq!(root.get("@sci"), Some(&Value::String("0e1".to_string())));
        assert_eq!(root.get("@ok"), Some(&Value::Bool(true)));
        assert_eq!(root.get("@nan"), Some(&Value::String("NaN".to_string())));
        assert_eq!(root.get("empty"), Some(&Value::Null));
        let items = root.get("item").expect("items").as_array().expect("arr");
        assert_eq!(items.len(), 3);

        // Malformed XML and malformed attributes
        assert!(xml_to_json("<root><a></root>").is_err());
        assert!(xml_to_json("<root a=\"1\" a=\"2\"></root>").is_err());
    }

    #[test]
    fn test_infer_value_variants() {
        assert_eq!(infer_value("0"), json!(0));
        assert_eq!(infer_value("42"), json!(42));
        assert_eq!(infer_value("007"), json!("007"));
        assert_eq!(infer_value("0.5"), json!(0.5));
        assert_eq!(infer_value("0e2"), json!("0e2"));
        assert_eq!(infer_value("-12.5"), json!(-12.5));
        assert_eq!(infer_value("NaN"), json!("NaN"));
        assert_eq!(infer_value("inf"), json!("inf"));
        assert_eq!(infer_value("true"), json!(true));
        assert_eq!(infer_value("false"), json!(false));
        assert_eq!(infer_value("hello"), json!("hello"));
    }

    #[test]
    fn test_json_col_type_observe_matrix() {
        use JsonColType as T;
        let big_u64 = Value::Number(Number::from(u64::MAX));
        let int_val = json!(1);
        let flt_val = json!(1.5);
        let bool_val = json!(true);
        let str_val = json!("abc");

        assert_eq!(T::Empty.observe(&Value::Null), Some(T::Empty));
        assert_eq!(T::Int.observe(&Value::Null), Some(T::Int));

        assert_eq!(T::Empty.observe(&bool_val), Some(T::Bool));
        assert_eq!(T::Bool.observe(&bool_val), Some(T::Bool));
        assert_eq!(T::Int.observe(&bool_val), Some(T::String));
        assert_eq!(T::Float.observe(&bool_val), Some(T::String));
        assert_eq!(T::String.observe(&bool_val), Some(T::String));

        assert_eq!(T::Empty.observe(&int_val), Some(T::Int));
        assert_eq!(T::Int.observe(&int_val), Some(T::Int));
        assert_eq!(T::Float.observe(&int_val), Some(T::Float));
        assert_eq!(T::Bool.observe(&int_val), Some(T::String));
        assert_eq!(T::String.observe(&int_val), Some(T::String));

        assert_eq!(T::Empty.observe(&flt_val), Some(T::Float));
        assert_eq!(T::Int.observe(&flt_val), Some(T::Float));
        assert_eq!(T::Float.observe(&flt_val), Some(T::Float));
        assert_eq!(T::Bool.observe(&flt_val), Some(T::String));
        assert_eq!(T::String.observe(&flt_val), Some(T::String));

        assert_eq!(T::Empty.observe(&big_u64), Some(T::Float));
        assert_eq!(T::Empty.observe(&str_val), Some(T::String));
        assert_eq!(T::Empty.observe(&json!([1, 2])), None);
        assert_eq!(T::Empty.observe(&json!({"a": 1})), None);
    }

    #[test]
    fn test_value_to_dataframe_and_single_row_series() {
        assert!(value_to_dataframe(&json!({})).is_none());
        assert!(value_to_dataframe(&json!(null)).is_none());
        assert!(value_to_dataframe(&json!(42)).is_none());
        assert!(value_to_dataframe(&json!([1, 2])).is_none());

        assert!(value_to_single_row_series("e".into(), &json!({})).is_none());
        assert!(value_to_single_row_series("ea".into(), &json!([])).is_none());
        assert!(value_to_single_row_series("na".into(), &json!([1, 2])).is_none());

        let obj = json!({
            "n": null,
            "b": true,
            "i": 7,
            "f": 2.5,
            "s": "text",
            "nested": { "k": "v" },
            "rows": [
                { "a": 1, "b": "x" },
                { "a": 2, "b": "y" }
            ]
        });
        let df = value_to_dataframe(&obj).expect("single row df");
        assert_eq!(df.height(), 1);
        assert_eq!(df.width(), 7);

        let arr_val = json!([
            {
                "null_col": null,
                "bool_col": true,
                "int_col": 1,
                "float_col": 1.5,
                "str_col": "a"
            },
            {
                "null_col": null,
                "bool_col": null,
                "int_col": null,
                "float_col": 2,
                "str_col": true
            },
            {
                "float_col": null,
                "str_col": false
            },
            {
                "str_col": 99
            },
            {
                "str_col": null
            }
        ]);
        let df2 = value_to_dataframe(&arr_val).expect("array df");
        assert_eq!(df2.height(), 5);
        assert_eq!(df2.column("null_col").expect("c0").dtype(), &DataType::Null);
        assert_eq!(
            df2.column("bool_col").expect("c1").dtype(),
            &DataType::Boolean
        );
        assert_eq!(df2.column("int_col").expect("c2").dtype(), &DataType::Int64);
        assert_eq!(
            df2.column("float_col").expect("c3").dtype(),
            &DataType::Float64
        );
        assert_eq!(
            df2.column("str_col").expect("c4").dtype(),
            &DataType::String
        );

        assert!(json_objects_to_dataframe(&[]).is_none());
        let empty_map = Map::new();
        assert!(json_objects_to_dataframe(&[&empty_map]).is_none());
    }
}
