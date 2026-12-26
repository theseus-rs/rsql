use file_type::FileType;
use polars::datatypes::{Float64Type, Int64Type, PlSmallStr};
use polars::frame::DataFrame;
use polars::io::SerReader;
use polars::prelude::{
    BooleanChunkedBuilder, ChunkedBuilder, Column, IntoLazy, IntoSeries, JsonReader,
    PrimitiveChunkedBuilder, StringChunkedBuilder,
};
use polars::series::Series;
use polars_sql::SQLContext;
use rsql_driver::Error::{ConversionError, IoError};
use rsql_driver::{Result, TypedDriver, UrlExtension};
use rsql_driver_polars::Connection;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Cursor};
use std::num::NonZeroUsize;
use url::Url;

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "yaml"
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
            read_yaml_dataframe(&file_name, infer_schema_length, ignore_errors)
        })
        .await
        .map_err(|error| IoError(error.to_string()))??;
        #[cfg(target_family = "wasm")]
        let data_frame = read_yaml_dataframe(&file_name, infer_schema_length, ignore_errors)?;

        let context = SQLContext::new();
        context.register(table_name.as_str(), data_frame.lazy());

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        let extensions = file_type.extensions();
        let media_types = file_type.media_types();
        media_types.contains(&"text/x-yaml")
            || media_types.contains(&"application/yaml")
            || extensions.contains(&"yml")
            || extensions.contains(&"yaml")
    }
}

rsql_driver::impl_dyn_driver!(Driver);

fn read_yaml_dataframe(
    file_name: &str,
    infer_schema_length: Option<NonZeroUsize>,
    ignore_errors: bool,
) -> Result<DataFrame> {
    let file = File::open(file_name)?;
    let yaml_value: Value = serde_saphyr::from_reader(BufReader::new(file))
        .map_err(|error| IoError(error.to_string()))?;

    // Fast path: directly build typed Polars columns for flat arrays of objects or single flat objects,
    // avoiding a full JSON string serialization + re-parse round-trip.
    if let Some(df) = flat_value_to_dataframe(&yaml_value) {
        return Ok(df);
    }

    // Fallback for deeply nested YAML structures.
    let json_bytes = serde_json::to_vec(&yaml_value).map_err(|error| IoError(error.to_string()))?;
    JsonReader::new(Cursor::new(json_bytes))
        .infer_schema_len(infer_schema_length)
        .with_ignore_errors(ignore_errors)
        .finish()
        .map_err(|error| IoError(error.to_string()))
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

fn flat_value_to_dataframe(value: &Value) -> Option<DataFrame> {
    match value {
        Value::Array(items) => {
            let objects: Option<Vec<&Map<String, Value>>> =
                items.iter().map(Value::as_object).collect();
            let objects = objects?;
            json_objects_to_dataframe(&objects)
        }
        Value::Object(map) => json_objects_to_dataframe(&[map]),
        _ => None,
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "integer YAML values in mixed int/float columns are promoted to f64"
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
    use rsql_driver::{ConnectionExt, QueryResultExt, Value as RsqlValue};
    use rsql_driver_test_utils::dataset_url;
    use serde_json::{Number, json};

    #[test]
    fn test_driver_metadata_and_file_type() {
        let driver = Driver;
        let plain_text = FileType::from_bytes(b"hello world");
        assert_eq!(TypedDriver::identifier(&driver), "yaml");
        assert_eq!(rsql_driver::Driver::identifier(&driver), "yaml");

        let yaml_types = FileType::from_extension("yaml");
        assert_ne!(yaml_types.len(), 0);
        assert!(
            yaml_types
                .iter()
                .any(|ft| TypedDriver::supports_file_type(&driver, ft))
        );
        let short_ext_types = FileType::from_extension("yml");
        assert!(
            short_ext_types
                .iter()
                .any(|ft| TypedDriver::supports_file_type(&driver, ft))
        );
        assert!(!TypedDriver::supports_file_type(&driver, plain_text));
        assert!(!rsql_driver::Driver::supports_file_type(
            &driver, plain_text
        ));
    }

    fn yaml_file_url(path: &std::path::Path) -> String {
        let path_str = path.to_string_lossy().replace('\\', "/");
        if path_str.starts_with('/') {
            format!("yaml://{path_str}")
        } else {
            format!("yaml:///{path_str}")
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_connect_flat_nested_params_and_errors() {
        let driver = Driver;
        let url = dataset_url("yaml", "users.yaml");

        let unlimited_url = format!("{url}?infer_schema_length=0&ignore_errors=true");
        let mut conn = rsql_driver::Driver::connect(&driver, &unlimited_url)
            .await
            .expect("connect unlimited");
        let mut res = conn
            .query("SELECT id, name FROM users ORDER BY id", &[])
            .await
            .expect("q1");
        let row = res
            .next()
            .await
            .expect("row")
            .expect("some")
            .to_owned_values()
            .expect("vals");
        assert_eq!(
            row,
            vec![RsqlValue::I64(1), RsqlValue::String("John Doe".to_string())]
        );
        drop(res);
        conn.close().await.expect("close");

        let limited_url = format!("{url}?infer_schema_length=20&ignore_errors=false");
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
            rsql_driver::Driver::connect(&driver, &format!("{url}?infer_schema_length=invalid"))
                .await
                .is_err()
        );
        assert!(
            rsql_driver::Driver::connect(&driver, "yaml:///nonexistent/path/missing.yaml")
                .await
                .is_err()
        );

        // Single flat object YAML
        let flat = std::env::temp_dir().join(format!("rsql_yaml_flat_{}.yaml", std::process::id()));
        std::fs::write(&flat, "id: 7\nname: Alice\nactive: true\n").expect("write flat");
        let flat_url = yaml_file_url(&flat);
        let mut fconn = rsql_driver::Driver::connect(&driver, &flat_url)
            .await
            .expect("flat connect");
        let fstem = flat.file_stem().expect("stem").to_string_lossy();
        let mut fres = fconn
            .query(&format!("SELECT id, name, active FROM {fstem}"), &[])
            .await
            .expect("flat query");
        let frow = fres
            .next()
            .await
            .expect("frow")
            .expect("some")
            .to_owned_values()
            .expect("vals");
        assert_eq!(
            frow,
            vec![
                RsqlValue::I64(7),
                RsqlValue::String("Alice".to_string()),
                RsqlValue::Bool(true)
            ]
        );
        drop(fres);
        fconn.close().await.expect("close flat");
        drop(std::fs::remove_file(&flat));

        // Nested YAML triggering JsonReader fallback
        let nested =
            std::env::temp_dir().join(format!("rsql_yaml_nested_{}.yaml", std::process::id()));
        std::fs::write(&nested, "user:\n  id: 1\n  tags:\n    - a\n    - b\n")
            .expect("write nested");
        let nested_url = yaml_file_url(&nested);
        let mut nconn = rsql_driver::Driver::connect(&driver, &nested_url)
            .await
            .expect("nested connect");
        let nstem = nested.file_stem().expect("stem").to_string_lossy();
        let mut nres = nconn
            .query(&format!("SELECT * FROM {nstem}"), &[])
            .await
            .expect("nested query");
        assert!(nres.next().await.expect("nrow").is_some());
        drop(nres);
        nconn.close().await.expect("close nested");
        drop(std::fs::remove_file(&nested));

        // Malformed YAML
        let bad = std::env::temp_dir().join(format!("rsql_yaml_bad_{}.yaml", std::process::id()));
        std::fs::write(&bad, ":\n  - [unclosed").expect("write bad");
        let bad_url = yaml_file_url(&bad);
        let err = rsql_driver::Driver::connect(&driver, &bad_url).await;
        drop(std::fs::remove_file(&bad));
        assert!(err.is_err());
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
    fn test_flat_value_and_objects_to_dataframe() {
        assert!(flat_value_to_dataframe(&json!(null)).is_none());
        assert!(flat_value_to_dataframe(&json!("str")).is_none());
        assert!(flat_value_to_dataframe(&json!([1, 2])).is_none());
        assert!(flat_value_to_dataframe(&json!({})).is_none());
        assert!(json_objects_to_dataframe(&[]).is_none());
        let empty_map = Map::new();
        assert!(json_objects_to_dataframe(&[&empty_map]).is_none());

        let single = flat_value_to_dataframe(&json!({"a": 1, "b": "hi"})).expect("single");
        assert_eq!(single.height(), 1);

        let arr = json!([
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
        let df = flat_value_to_dataframe(&arr).expect("array df");
        assert_eq!(df.height(), 5);
        assert_eq!(df.column("null_col").expect("c0").dtype(), &DataType::Null);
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
    }
}
