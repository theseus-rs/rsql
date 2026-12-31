use file_type::FileType;
use polars::datatypes::{Float64Type, Int64Type, PlSmallStr, UInt64Type};
use polars::frame::DataFrame;
use polars::io::SerReader;
use polars::prelude::{
    BooleanChunkedBuilder, ChunkedBuilder, Column, IntoLazy, IntoSeries, JsonReader,
    PrimitiveChunkedBuilder, StringChunkedBuilder,
};
use polars::series::Series;
use polars_sql::SQLContext;
use rsql_driver::{Error, Result, TypedDriver, UrlExtension, open_regular_file};
use rsql_driver_polars::Connection;
use serde_json::{Map, Value};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::io::{BufReader, Cursor, Read as _};
use std::num::NonZeroUsize;
use std::path::Path;
use url::Url;

const MAX_YAML_INPUT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_YAML_COLUMNS: usize = 4_096;
const MAX_YAML_CELLS: usize = 5_000_000;
const MAX_YAML_ROWS: usize = 5_000_000;
const MAX_YAML_DEPTH: usize = 128;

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
        if ignore_errors {
            return Err(Error::invalid_url(
                "ignore_errors=true is not supported by the yaml driver",
            ));
        }
        let infer_schema_length = match query_parameters.get("infer_schema_length") {
            Some(infer_schema_length) => {
                let length = infer_schema_length
                    .parse::<usize>()
                    .map_err(|error| Error::conversion(error.to_string()))?;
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
        .map_err(Error::io_from)??;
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

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
struct PathDigest {
    fnv1a: u64,
    mix: u64,
    len: usize,
}

impl PathDigest {
    const fn new() -> Self {
        Self {
            fnv1a: 0xcbf2_9ce4_8422_2325,
            mix: 0x9e37_79b9_7f4a_7c15,
            len: 0,
        }
    }

    fn child_field(self, key: &str) -> Self {
        let mut key_fnv1a: u64 = 0xcbf2_9ce4_8422_2325;
        let mut key_mix: u64 = 0x9e37_79b9_7f4a_7c15;
        for &b in key.as_bytes() {
            key_fnv1a ^= u64::from(b);
            key_fnv1a = key_fnv1a.wrapping_mul(0x0100_0000_01b3);
            key_mix = key_mix.rotate_left(13).wrapping_mul(0xff51_afd7_ed55_8ccd) ^ u64::from(b);
        }
        let fnv1a = (self.fnv1a ^ 0xFF).wrapping_mul(0x0100_0000_01b3)
            ^ key_fnv1a.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mix = self.mix.rotate_left(17).wrapping_mul(0xff51_afd7_ed55_8ccd)
            ^ key_mix.rotate_right(11)
            ^ (key.len() as u64);
        Self {
            fnv1a,
            mix,
            len: self.len.saturating_add(1),
        }
    }

    const fn child_array_elem(self) -> Self {
        let fnv1a = (self.fnv1a ^ 0xA5).wrapping_mul(0x0100_0000_01b3) ^ 0x517c_c1b7_2722_0a95;
        let mix =
            self.mix.rotate_left(23).wrapping_mul(0xff51_afd7_ed55_8ccd) ^ 0x2545_f491_4f6c_dd1d;
        Self {
            fnv1a,
            mix,
            len: self.len.saturating_add(1),
        }
    }
}

#[derive(Clone, Copy)]
struct ArrayScopeState {
    elem_count: usize,
    distinct_fields: usize,
}

impl ArrayScopeState {
    const fn cells(self) -> usize {
        if self.elem_count == 0 {
            0
        } else if self.distinct_fields == 0 {
            self.elem_count
        } else {
            self.elem_count.saturating_mul(self.distinct_fields)
        }
    }
}

struct YamlSchemaTracker<'a> {
    keys_by_path: HashMap<PathDigest, HashSet<&'a str>>,
    scopes: HashMap<PathDigest, ArrayScopeState>,
    total_cells: usize,
}

impl<'a> YamlSchemaTracker<'a> {
    fn new() -> Self {
        Self {
            keys_by_path: HashMap::new(),
            scopes: HashMap::new(),
            total_cells: 0,
        }
    }

    fn record_array_element(&mut self, array_scope: PathDigest) -> Result<()> {
        let (old_cells, new_cells, elem_count, distinct_fields) =
            match self.scopes.entry(array_scope) {
                Entry::Occupied(mut occupied) => {
                    let state = occupied.get_mut();
                    let old = state.cells();
                    state.elem_count = state.elem_count.saturating_add(1);
                    (old, state.cells(), state.elem_count, state.distinct_fields)
                }
                Entry::Vacant(vacant) => {
                    let state = vacant.insert(ArrayScopeState {
                        elem_count: 1,
                        distinct_fields: 0,
                    });
                    (0, state.cells(), state.elem_count, state.distinct_fields)
                }
            };
        if elem_count > MAX_YAML_ROWS {
            return Err(Error::io(format!(
                "YAML array length ({elem_count}) exceeds maximum allowed row count of {MAX_YAML_ROWS}"
            )));
        }
        self.total_cells = self
            .total_cells
            .saturating_sub(old_cells)
            .saturating_add(new_cells);
        if new_cells > MAX_YAML_CELLS || self.total_cells > MAX_YAML_CELLS {
            return Err(Error::io(format!(
                "YAML columnar expansion ({elem_count} elements x {distinct_fields} distinct fields) exceeds maximum allowed limit of {MAX_YAML_CELLS} cells"
            )));
        }
        Ok(())
    }

    fn record_key(
        &mut self,
        object_path: PathDigest,
        array_scope: PathDigest,
        key: &'a str,
    ) -> Result<()> {
        let entry = self.keys_by_path.entry(object_path).or_default();
        if !entry.insert(key) {
            return Ok(());
        }
        if entry.len() > MAX_YAML_COLUMNS {
            return Err(Error::io(format!(
                "YAML object column count exceeds maximum allowed limit of {MAX_YAML_COLUMNS}"
            )));
        }
        let (old_cells, new_cells, elem_count, distinct_fields) =
            match self.scopes.entry(array_scope) {
                Entry::Occupied(mut occupied) => {
                    let state = occupied.get_mut();
                    let old = state.cells();
                    state.distinct_fields = state.distinct_fields.saturating_add(1);
                    (old, state.cells(), state.elem_count, state.distinct_fields)
                }
                Entry::Vacant(vacant) => {
                    let state = vacant.insert(ArrayScopeState {
                        elem_count: 1,
                        distinct_fields: 1,
                    });
                    (0, state.cells(), state.elem_count, state.distinct_fields)
                }
            };
        self.total_cells = self
            .total_cells
            .saturating_sub(old_cells)
            .saturating_add(new_cells);
        if new_cells > MAX_YAML_CELLS || self.total_cells > MAX_YAML_CELLS {
            return Err(Error::io(format!(
                "YAML columnar expansion ({elem_count} elements x {distinct_fields} distinct fields) exceeds maximum allowed limit of {MAX_YAML_CELLS} cells"
            )));
        }
        Ok(())
    }
}

fn validate_yaml_value_node<'a>(
    value: &'a Value,
    depth: usize,
    path: PathDigest,
    array_scope: PathDigest,
    tracker: &mut YamlSchemaTracker<'a>,
) -> Result<()> {
    if depth > MAX_YAML_DEPTH {
        return Err(Error::io(format!(
            "YAML nesting depth exceeds maximum allowed depth of {MAX_YAML_DEPTH}"
        )));
    }
    match value {
        Value::Array(items) => {
            if items.len() > MAX_YAML_ROWS {
                return Err(Error::io(format!(
                    "YAML array length ({}) exceeds maximum allowed row count of {MAX_YAML_ROWS}",
                    items.len()
                )));
            }
            let elem_scope = path.child_array_elem();
            for item in items {
                tracker.record_array_element(elem_scope)?;
                validate_yaml_value_node(item, depth + 1, elem_scope, elem_scope, tracker)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            if map.len() > MAX_YAML_COLUMNS {
                return Err(Error::io(format!(
                    "YAML object column count ({}) exceeds maximum allowed limit of {MAX_YAML_COLUMNS}",
                    map.len()
                )));
            }
            for (key, child) in map {
                tracker.record_key(path, array_scope, key.as_str())?;
                let child_path = path.child_field(key.as_str());
                validate_yaml_value_node(child, depth + 1, child_path, array_scope, tracker)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_yaml_value_limits(value: &Value, depth: usize) -> Result<()> {
    let mut tracker = YamlSchemaTracker::new();
    let root = PathDigest::new();
    validate_yaml_value_node(value, depth, root, root, &mut tracker)
}

fn read_yaml_dataframe(
    file_name: &str,
    infer_schema_length: Option<NonZeroUsize>,
    ignore_errors: bool,
) -> Result<DataFrame> {
    let file = open_regular_file(Path::new(file_name))?;
    let file_len = file.metadata()?.len();
    if file_len > MAX_YAML_INPUT_BYTES {
        return Err(Error::io(format!(
            "YAML file size ({file_len} bytes) exceeds maximum allowed size of {MAX_YAML_INPUT_BYTES} bytes"
        )));
    }
    let mut options = serde_saphyr::Options::default();
    if let Some(budget) = options.budget.as_mut() {
        budget.max_reader_input_bytes =
            Some(usize::try_from(MAX_YAML_INPUT_BYTES).unwrap_or(usize::MAX));
    }
    let limited = file.take(MAX_YAML_INPUT_BYTES.saturating_add(1));
    let yaml_value: Value =
        serde_saphyr::from_reader_with_options(BufReader::new(limited), options)
            .map_err(Error::io_from)?;

    validate_yaml_value_limits(&yaml_value, 0)?;

    // Fast path: directly build typed Polars columns for flat arrays of objects or single flat objects,
    // avoiding a full JSON string serialization + re-parse round-trip.
    let df = if let Some(df) = flat_value_to_dataframe(&yaml_value)? {
        df
    } else {
        // Fallback for deeply nested YAML structures.
        let json_bytes = serde_json::to_vec(&yaml_value).map_err(Error::io_from)?;
        if u64::try_from(json_bytes.len()).unwrap_or(u64::MAX) > MAX_YAML_INPUT_BYTES {
            return Err(Error::io(format!(
                "YAML converted JSON size exceeds maximum allowed size of {MAX_YAML_INPUT_BYTES} bytes"
            )));
        }
        JsonReader::new(Cursor::new(json_bytes))
            .infer_schema_len(infer_schema_length)
            .with_ignore_errors(ignore_errors)
            .finish()
            .map_err(Error::io_from)?
    };
    if df.height() > MAX_YAML_ROWS {
        return Err(Error::io(format!(
            "YAML file exceeds maximum allowed row count of {MAX_YAML_ROWS}"
        )));
    }
    let max_bytes_usize = usize::try_from(MAX_YAML_INPUT_BYTES).unwrap_or(usize::MAX);
    if df.estimated_size() > max_bytes_usize {
        return Err(Error::io(format!(
            "YAML in-memory size exceeds maximum allowed limit of {MAX_YAML_INPUT_BYTES} bytes"
        )));
    }
    Ok(df)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum JsonColType {
    Empty,
    Bool,
    PosInt,
    NegInt,
    UInt,
    Float,
    String,
}

impl JsonColType {
    fn observe(self, value: &Value) -> Option<Self> {
        match value {
            Value::Null => Some(self),
            Value::Bool(_) => Some(match self {
                Self::Empty | Self::Bool => Self::Bool,
                Self::PosInt | Self::NegInt | Self::UInt | Self::Float | Self::String => {
                    Self::String
                }
            }),
            Value::Number(num) => {
                if let Some(v) = num.as_i64() {
                    if v >= 0 {
                        Some(match self {
                            Self::Empty | Self::PosInt => Self::PosInt,
                            Self::NegInt => Self::NegInt,
                            Self::UInt => Self::UInt,
                            Self::Float => Self::Float,
                            Self::Bool | Self::String => Self::String,
                        })
                    } else {
                        Some(match self {
                            Self::Empty | Self::PosInt | Self::NegInt => Self::NegInt,
                            Self::Float => Self::Float,
                            Self::UInt | Self::Bool | Self::String => Self::String,
                        })
                    }
                } else if num.as_u64().is_some() {
                    // Unsigned integers > i64::MAX must not silently lose precision via f64.
                    Some(match self {
                        Self::Empty | Self::PosInt | Self::UInt => Self::UInt,
                        Self::NegInt | Self::Float | Self::Bool | Self::String => Self::String,
                    })
                } else {
                    Some(match self {
                        Self::Empty | Self::PosInt | Self::NegInt | Self::Float => Self::Float,
                        Self::UInt | Self::Bool | Self::String => Self::String,
                    })
                }
            }
            Value::String(_) => Some(Self::String),
            Value::Array(_) | Value::Object(_) => None,
        }
    }
}

fn flat_value_to_dataframe(value: &Value) -> Result<Option<DataFrame>> {
    match value {
        Value::Array(items) => {
            let Some(objects) = items
                .iter()
                .map(Value::as_object)
                .collect::<Option<Vec<_>>>()
            else {
                return Ok(None);
            };
            json_objects_to_dataframe(&objects)
        }
        Value::Object(map) => json_objects_to_dataframe(&[map]),
        _ => Ok(None),
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "integer YAML values in mixed int/float columns are promoted to f64"
)]
fn build_json_column_series(
    col_name: &str,
    col_type: JsonColType,
    objects: &[&Map<String, Value>],
) -> Series {
    let row_count = objects.len();
    let name = PlSmallStr::from(col_name);
    match col_type {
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
        JsonColType::PosInt | JsonColType::NegInt => {
            let mut builder = PrimitiveChunkedBuilder::<Int64Type>::new(name, row_count);
            for obj in objects {
                match obj.get(col_name).and_then(Value::as_i64) {
                    Some(v) => builder.append_value(v),
                    None => builder.append_null(),
                }
            }
            builder.finish().into_series()
        }
        JsonColType::UInt => {
            let mut builder = PrimitiveChunkedBuilder::<UInt64Type>::new(name, row_count);
            for obj in objects {
                match obj.get(col_name).and_then(Value::as_u64) {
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
    }
}

fn json_objects_to_dataframe(objects: &[&Map<String, Value>]) -> Result<Option<DataFrame>> {
    if objects.is_empty() {
        return Ok(None);
    }

    let mut col_names: Vec<&str> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for obj in objects {
        for key in obj.keys() {
            if seen.insert(key.as_str()) {
                col_names.push(key.as_str());
                if col_names.len() > MAX_YAML_COLUMNS {
                    return Err(Error::io(format!(
                        "YAML table column count exceeds maximum of {MAX_YAML_COLUMNS}"
                    )));
                }
            }
        }
    }
    if col_names.is_empty() {
        return Ok(None);
    }
    let dense_cells = objects.len().saturating_mul(col_names.len());
    if dense_cells > MAX_YAML_CELLS {
        return Err(Error::io(format!(
            "YAML table cell count ({dense_cells}) exceeds maximum of {MAX_YAML_CELLS}"
        )));
    }

    let mut col_types = vec![JsonColType::Empty; col_names.len()];
    for obj in objects {
        for (&col_name, ty) in col_names.iter().zip(&mut col_types) {
            if let Some(val) = obj.get(col_name) {
                let Some(updated) = ty.observe(val) else {
                    return Ok(None);
                };
                *ty = updated;
            }
        }
    }

    let mut columns = Vec::with_capacity(col_names.len());
    for (&col_name, col_type) in col_names.iter().zip(col_types) {
        let series = build_json_column_series(col_name, col_type, objects);
        columns.push(Column::from(series));
    }

    Ok(DataFrame::new_infer_height(columns).ok())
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

    fn yaml_file_url(path: &Path) -> String {
        Url::from_file_path(path)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "yaml://", 1)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_connect_flat_nested_params_and_errors() {
        let driver = Driver;
        let url = dataset_url("yaml", "users.yaml");

        let unlimited_url = format!("{url}?infer_schema_length=0");
        let mut conn = rsql_driver::Driver::connect(&driver, &unlimited_url)
            .await
            .expect("connect unlimited");
        let mut res = conn
            .query("SELECT id, name FROM users ORDER BY id", ())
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

        assert!(
            rsql_driver::Driver::connect(&driver, &format!("{url}?ignore_errors=true"))
                .await
                .is_err()
        );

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
            .query(&format!("SELECT id, name, active FROM {fstem}"), ())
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
            .query(&format!("SELECT * FROM {nstem}"), ())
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
        assert_eq!(T::PosInt.observe(&Value::Null), Some(T::PosInt));

        assert_eq!(T::Empty.observe(&bool_val), Some(T::Bool));
        assert_eq!(T::Bool.observe(&bool_val), Some(T::Bool));
        assert_eq!(T::PosInt.observe(&bool_val), Some(T::String));
        assert_eq!(T::Float.observe(&bool_val), Some(T::String));
        assert_eq!(T::String.observe(&bool_val), Some(T::String));

        assert_eq!(T::Empty.observe(&int_val), Some(T::PosInt));
        assert_eq!(T::PosInt.observe(&int_val), Some(T::PosInt));
        assert_eq!(T::Float.observe(&int_val), Some(T::Float));
        assert_eq!(T::Bool.observe(&int_val), Some(T::String));
        assert_eq!(T::String.observe(&int_val), Some(T::String));

        assert_eq!(T::Empty.observe(&flt_val), Some(T::Float));
        assert_eq!(T::PosInt.observe(&flt_val), Some(T::Float));
        assert_eq!(T::Float.observe(&flt_val), Some(T::Float));
        assert_eq!(T::Bool.observe(&flt_val), Some(T::String));
        assert_eq!(T::String.observe(&flt_val), Some(T::String));

        assert_eq!(T::Empty.observe(&big_u64), Some(T::UInt));
        assert_eq!(T::PosInt.observe(&big_u64), Some(T::UInt));
        assert_eq!(T::NegInt.observe(&big_u64), Some(T::String));
        assert_eq!(T::Empty.observe(&str_val), Some(T::String));
        assert_eq!(T::Empty.observe(&json!([1, 2])), None);
        assert_eq!(T::Empty.observe(&json!({"a": 1})), None);
    }

    #[test]
    fn test_flat_value_and_objects_to_dataframe() {
        assert!(flat_value_to_dataframe(&json!(null)).expect("ok").is_none());
        assert!(
            flat_value_to_dataframe(&json!("str"))
                .expect("ok")
                .is_none()
        );
        assert!(
            flat_value_to_dataframe(&json!([1, 2]))
                .expect("ok")
                .is_none()
        );
        assert!(flat_value_to_dataframe(&json!({})).expect("ok").is_none());
        assert!(json_objects_to_dataframe(&[]).expect("ok").is_none());
        let empty_map = Map::new();
        assert!(
            json_objects_to_dataframe(&[&empty_map])
                .expect("ok")
                .is_none()
        );

        let single = flat_value_to_dataframe(&json!({"a": 1, "b": "hi"}))
            .expect("ok")
            .expect("single");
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
        let df = flat_value_to_dataframe(&arr)
            .expect("ok")
            .expect("array df");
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

        // Sparse-key quadratic memory bomb must return Err instead of falling back (HIGH-10)
        let sparse_maps: Vec<Map<String, Value>> = (0..=MAX_YAML_COLUMNS)
            .map(|i| {
                let mut m = Map::new();
                m.insert(format!("k{i}"), json!(1));
                m
            })
            .collect();
        let sparse_refs: Vec<&Map<String, Value>> = sparse_maps.iter().collect();
        assert!(json_objects_to_dataframe(&sparse_refs).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_yaml_cross_row_nested_list_struct_schema_union_rejected() {
        use std::fmt::Write as _;

        // Construct a wide struct with 4,000 keys (under MAX_YAML_COLUMNS = 4,096).
        let mut wide_map = Map::with_capacity(4_000);
        for i in 0..4_000 {
            wide_map.insert(format!("k{i}"), json!(1));
        }
        let wide_val = Value::Object(wide_map);
        let narrow_val = json!({"k0": 1});

        // Forward order: row 0 has wide struct inside `a[]`, rows 1..2000 have narrow struct.
        let mut forward_rows = Vec::with_capacity(2_001);
        forward_rows.push(json!({"a": [wide_val.clone()]}));
        for _ in 0..2_000 {
            forward_rows.push(json!({"a": [narrow_val.clone()]}));
        }
        assert!(validate_yaml_value_limits(&Value::Array(forward_rows), 0).is_err());

        // Reverse order: 2,000 narrow rows followed by 1 wide row.
        let mut reverse_rows = Vec::with_capacity(2_001);
        for _ in 0..2_000 {
            reverse_rows.push(json!({"a": [{}]}));
        }
        reverse_rows.push(json!({"a": [wide_val.clone()]}));
        assert!(validate_yaml_value_limits(&Value::Array(reverse_rows), 0).is_err());

        // Nested struct inside nested list (`a[].b.k0..k3999`).
        let mut nested_rows = Vec::with_capacity(2_001);
        nested_rows.push(json!({"a": [{"b": wide_val}]}));
        for _ in 0..2_000 {
            nested_rows.push(json!({"a": [{}]}));
        }
        assert!(validate_yaml_value_limits(&Value::Array(nested_rows), 0).is_err());

        // End-to-end YAML file triggering cross-row nested `List<Struct>` union via Driver::connect.
        let mut yaml = String::from("- a:\n    - {");
        for i in 0..4_000 {
            if i > 0 {
                yaml.push_str(", ");
            }
            write!(yaml, "k{i}: 1").expect("write");
        }
        yaml.push_str("}\n");
        for _ in 0..1_500 {
            yaml.push_str("- a:\n    - {k0: 1}\n");
        }

        let path = std::env::temp_dir().join(format!(
            "rsql_yaml_nested_list_bomb_{}.yaml",
            std::process::id()
        ));
        std::fs::write(&path, &yaml).expect("write yaml bomb");
        let res = rsql_driver::Driver::connect(&Driver, &yaml_file_url(&path)).await;
        drop(std::fs::remove_file(&path));
        assert!(res.is_err());
    }
}
