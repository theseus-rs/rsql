use file_type::FileType;
use indexmap::IndexMap;
use polars::datatypes::{Float64Type, Int64Type, PlSmallStr, UInt64Type};
use polars::frame::DataFrame;
use polars::io::SerReader;
use polars::prelude::{
    BooleanChunkedBuilder, ChunkedBuilder, Column, IntoLazy, IntoSeries, JsonReader, NamedFrom,
    PrimitiveChunkedBuilder, StringChunkedBuilder, StructChunked,
};
use polars::series::Series;
use polars_sql::SQLContext;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use rsql_driver::{Error, Result, TypedDriver, UrlExtension, open_regular_file};
use rsql_driver_polars::Connection;
use serde_json::{Map, Number, Value, json};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Cursor, Read as _};
use std::num::NonZeroUsize;
use std::path::Path;
use url::Url;

const MAX_XML_DEPTH: usize = 128;
const MAX_XML_ELEMENTS: usize = 1_000_000;
const MAX_XML_INPUT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_XML_ATTRIBUTES_PER_ELEMENT: usize = 256;
const MAX_XML_TOTAL_ATTRIBUTES: usize = 2_000_000;
const MAX_XML_TOTAL_TEXT_BYTES: usize = 64 * 1024 * 1024;
const MAX_XML_COLUMNS: usize = 4_096;
const MAX_XML_CELLS: usize = 5_000_000;
const MAX_XML_ROWS: usize = 5_000_000;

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
        if ignore_errors {
            return Err(Error::invalid_url(
                "ignore_errors=true is not supported by the xml driver",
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
            read_xml_dataframe(&file_name, infer_schema_length, ignore_errors)
        })
        .await
        .map_err(Error::io_from)??;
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

struct XmlSchemaTracker<'a> {
    keys_by_path: HashMap<PathDigest, HashSet<&'a str>>,
    scopes: HashMap<PathDigest, ArrayScopeState>,
    total_cells: usize,
}

impl<'a> XmlSchemaTracker<'a> {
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
        if elem_count > MAX_XML_ROWS {
            return Err(Error::io(format!(
                "XML array length ({elem_count}) exceeds maximum allowed row count of {MAX_XML_ROWS}"
            )));
        }
        self.total_cells = self
            .total_cells
            .saturating_sub(old_cells)
            .saturating_add(new_cells);
        if new_cells > MAX_XML_CELLS || self.total_cells > MAX_XML_CELLS {
            return Err(Error::io(format!(
                "XML columnar expansion ({elem_count} elements x {distinct_fields} distinct fields) exceeds maximum allowed limit of {MAX_XML_CELLS} cells"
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
        if entry.len() > MAX_XML_COLUMNS {
            return Err(Error::io(format!(
                "XML object column count exceeds maximum allowed limit of {MAX_XML_COLUMNS}"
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
        if new_cells > MAX_XML_CELLS || self.total_cells > MAX_XML_CELLS {
            return Err(Error::io(format!(
                "XML columnar expansion ({elem_count} elements x {distinct_fields} distinct fields) exceeds maximum allowed limit of {MAX_XML_CELLS} cells"
            )));
        }
        Ok(())
    }
}

fn validate_xml_value_node<'a>(
    value: &'a Value,
    depth: usize,
    path: PathDigest,
    array_scope: PathDigest,
    tracker: &mut XmlSchemaTracker<'a>,
) -> Result<()> {
    if depth > MAX_XML_DEPTH {
        return Err(Error::io(format!(
            "XML nesting depth exceeds maximum allowed depth of {MAX_XML_DEPTH}"
        )));
    }
    match value {
        Value::Array(items) => {
            if items.len() > MAX_XML_ROWS {
                return Err(Error::io(format!(
                    "XML array length ({}) exceeds maximum allowed row count of {MAX_XML_ROWS}",
                    items.len()
                )));
            }
            let elem_scope = path.child_array_elem();
            for item in items {
                tracker.record_array_element(elem_scope)?;
                validate_xml_value_node(item, depth + 1, elem_scope, elem_scope, tracker)?;
            }
            Ok(())
        }
        Value::Object(map) => {
            if map.len() > MAX_XML_COLUMNS {
                return Err(Error::io(format!(
                    "XML object column count ({}) exceeds maximum allowed limit of {MAX_XML_COLUMNS}",
                    map.len()
                )));
            }
            for (key, child) in map {
                tracker.record_key(path, array_scope, key.as_str())?;
                let child_path = path.child_field(key.as_str());
                validate_xml_value_node(child, depth + 1, child_path, array_scope, tracker)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_xml_value_limits(value: &Value, depth: usize) -> Result<()> {
    let mut tracker = XmlSchemaTracker::new();
    let root = PathDigest::new();
    validate_xml_value_node(value, depth, root, root, &mut tracker)
}

fn read_xml_dataframe(
    file_name: &str,
    infer_schema_length: Option<NonZeroUsize>,
    ignore_errors: bool,
) -> Result<DataFrame> {
    let file = open_regular_file(Path::new(file_name))?;
    let file_len = file.metadata()?.len();
    if file_len > MAX_XML_INPUT_BYTES {
        return Err(Error::io(format!(
            "XML file size ({file_len} bytes) exceeds maximum allowed size of {MAX_XML_INPUT_BYTES} bytes"
        )));
    }
    let limited = file.take(MAX_XML_INPUT_BYTES.saturating_add(1));
    let reader = Reader::from_reader(BufReader::new(limited));
    let value = xml_reader_to_json(reader)?;

    validate_xml_value_limits(&value, 0)?;

    let df = if let Some(df) = value_to_dataframe(&value)? {
        df
    } else {
        let json_bytes = serde_json::to_vec(&value).map_err(Error::io_from)?;
        if u64::try_from(json_bytes.len()).unwrap_or(u64::MAX) > MAX_XML_INPUT_BYTES {
            return Err(Error::io(format!(
                "XML converted JSON size exceeds maximum allowed size of {MAX_XML_INPUT_BYTES} bytes"
            )));
        }
        JsonReader::new(Cursor::new(json_bytes))
            .infer_schema_len(infer_schema_length)
            .with_ignore_errors(ignore_errors)
            .finish()
            .map_err(Error::io_from)?
    };
    if df.height() > MAX_XML_ROWS {
        return Err(Error::io(format!(
            "XML file exceeds maximum allowed row count of {MAX_XML_ROWS}"
        )));
    }
    let max_bytes_usize = usize::try_from(MAX_XML_INPUT_BYTES).unwrap_or(usize::MAX);
    if df.estimated_size() > max_bytes_usize {
        return Err(Error::io(format!(
            "XML in-memory size exceeds maximum allowed limit of {MAX_XML_INPUT_BYTES} bytes"
        )));
    }
    Ok(df)
}

/// Convert XML to JSON so that it can be read by Polars
#[doc(hidden)]
pub fn xml_to_json(xml: &str) -> Result<Value> {
    xml_reader_to_json(Reader::from_str(xml))
}

struct XmlFrame {
    name: String,
    attributes: IndexMap<String, Value>,
    text: String,
    has_cdata: bool,
}

fn parse_element_attributes(
    e: &BytesStart<'_>,
    total_attributes: &mut usize,
    total_text_bytes: &mut usize,
) -> Result<IndexMap<String, Value>> {
    let mut element = IndexMap::new();
    let mut elem_attrs = 0usize;
    // Store all attributes as key-value pairs where the name is prefixed with '@'
    for attribute in e.attributes() {
        elem_attrs = elem_attrs.saturating_add(1);
        if elem_attrs > MAX_XML_ATTRIBUTES_PER_ELEMENT {
            return Err(Error::io(format!(
                "XML element attribute count exceeds maximum of {MAX_XML_ATTRIBUTES_PER_ELEMENT}"
            )));
        }
        *total_attributes = total_attributes.saturating_add(1);
        if *total_attributes > MAX_XML_TOTAL_ATTRIBUTES {
            return Err(Error::io(format!(
                "XML total attribute count exceeds maximum of {MAX_XML_TOTAL_ATTRIBUTES}"
            )));
        }
        let attribute = attribute.map_err(|error| Error::io(error.to_string()))?;
        let name = attribute.key.as_ref();
        let unescaped = attribute
            .normalized_value(quick_xml::XmlVersion::Implicit1_0)
            .map_err(|error| Error::io(error.to_string()))?;
        *total_text_bytes = total_text_bytes
            .saturating_add(name.len())
            .saturating_add(unescaped.len());
        if *total_text_bytes > MAX_XML_TOTAL_TEXT_BYTES {
            return Err(Error::io(format!(
                "XML cumulative text size exceeds maximum of {MAX_XML_TOTAL_TEXT_BYTES} bytes"
            )));
        }
        let value = infer_value(unescaped.as_ref());
        element.insert(format!("@{name}"), value);
    }
    Ok(element)
}

fn attach_element_value(stack: &mut [XmlFrame], name: String, value: Value) -> Option<Value> {
    if let Some(parent) = stack.last_mut() {
        match parent.attributes.get_mut(&name) {
            Some(existing) => {
                if let Value::Array(arr) = existing {
                    arr.push(value);
                } else {
                    let prev = std::mem::replace(existing, Value::Null);
                    *existing = Value::Array(vec![prev, value]);
                }
            }
            None => {
                parent.attributes.insert(name, value);
            }
        }
        None
    } else {
        Some(json!({ name: value }))
    }
}

fn finalize_xml_frame(mut frame: XmlFrame) -> (String, Value) {
    if frame.has_cdata {
        if !frame.text.is_empty() {
            frame
                .attributes
                .insert("#text".to_string(), Value::String(frame.text));
        }
    } else {
        let trimmed = frame.text.trim();
        if !trimmed.is_empty() {
            frame
                .attributes
                .insert("#text".to_string(), infer_value(trimmed));
        }
    }

    let value = if frame.attributes.len() == 1 && frame.attributes.contains_key("#text") {
        frame
            .attributes
            .shift_remove("#text")
            .unwrap_or(Value::Null)
    } else if frame.attributes.is_empty() {
        Value::Null
    } else {
        let mut map = Map::with_capacity(frame.attributes.len());
        for (k, v) in frame.attributes {
            map.insert(k, v);
        }
        Value::Object(map)
    };
    (frame.name, value)
}

fn resolve_entity_ref(e: &quick_xml::events::BytesRef<'_>, out: &mut String) -> Result<()> {
    if let Some(ch) = e
        .resolve_char_ref()
        .map_err(|error| Error::io(error.to_string()))?
    {
        out.push(ch);
        return Ok(());
    }
    let resolved = match e.as_ref() {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        other => {
            return Err(Error::io(format!(
                "Unsupported XML entity reference: &{other};"
            )));
        }
    };
    out.push_str(resolved);
    Ok(())
}

fn check_xml_element_limits(element_count: &mut usize, depth: usize) -> Result<()> {
    *element_count = element_count.saturating_add(1);
    if *element_count > MAX_XML_ELEMENTS {
        return Err(Error::io(format!(
            "XML element count exceeds maximum of {MAX_XML_ELEMENTS}"
        )));
    }
    if depth >= MAX_XML_DEPTH {
        return Err(Error::io(format!(
            "XML nesting depth exceeds maximum of {MAX_XML_DEPTH}"
        )));
    }
    Ok(())
}

fn add_xml_text_bytes(total_text_bytes: &mut usize, added: usize) -> Result<()> {
    *total_text_bytes = total_text_bytes.saturating_add(added);
    if *total_text_bytes > MAX_XML_TOTAL_TEXT_BYTES {
        return Err(Error::io(format!(
            "XML cumulative text size exceeds maximum of {MAX_XML_TOTAL_TEXT_BYTES} bytes"
        )));
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "parses XML elements, attributes, text, CDATA, and trailing-content validation in one streaming state machine"
)]
fn xml_reader_to_json<R: BufRead>(mut reader: Reader<R>) -> Result<Value> {
    // Keep internal spaces intact around GeneralRef entity splits (e.g. `Tom &amp; Jerry`);
    // whitespace is trimmed when finalizing an element's accumulated text on Event::End.
    reader.config_mut().trim_text(false);
    let mut buffer = Vec::new();
    let mut stack: Vec<XmlFrame> = Vec::new();
    let mut root_value: Option<Value> = None;
    let mut element_count: usize = 0;
    let mut total_attributes: usize = 0;
    let mut total_text_bytes: usize = 0;

    loop {
        if reader.buffer_position() > MAX_XML_INPUT_BYTES {
            return Err(Error::io(format!(
                "XML input exceeds maximum allowed size of {MAX_XML_INPUT_BYTES} bytes"
            )));
        }
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(e)) => {
                if root_value.is_some() {
                    return Err(Error::io(
                        "Invalid XML: unexpected trailing element after root element".to_string(),
                    ));
                }
                check_xml_element_limits(&mut element_count, stack.len())?;
                let name = e.name().as_ref().to_owned();
                let attributes =
                    parse_element_attributes(&e, &mut total_attributes, &mut total_text_bytes)?;
                stack.push(XmlFrame {
                    name,
                    attributes,
                    text: String::new(),
                    has_cdata: false,
                });
            }
            Ok(Event::Empty(e)) => {
                if root_value.is_some() {
                    return Err(Error::io(
                        "Invalid XML: unexpected trailing element after root element".to_string(),
                    ));
                }
                check_xml_element_limits(&mut element_count, stack.len())?;
                let name = e.name().as_ref().to_owned();
                let attributes =
                    parse_element_attributes(&e, &mut total_attributes, &mut total_text_bytes)?;
                let (name, value) = finalize_xml_frame(XmlFrame {
                    name,
                    attributes,
                    text: String::new(),
                    has_cdata: false,
                });
                if let Some(root) = attach_element_value(&mut stack, name, value) {
                    root_value = Some(root);
                }
            }
            Ok(Event::Text(e)) => {
                if let Some(frame) = stack.last_mut() {
                    add_xml_text_bytes(&mut total_text_bytes, e.len())?;
                    frame.text.push_str(&e);
                } else if !e.trim().is_empty() {
                    return Err(Error::io(
                        "Invalid XML: unexpected text content outside root element".to_string(),
                    ));
                }
            }
            Ok(Event::CData(e)) => {
                if let Some(frame) = stack.last_mut() {
                    add_xml_text_bytes(&mut total_text_bytes, e.len())?;
                    frame.text.push_str(&e);
                    frame.has_cdata = true;
                } else {
                    return Err(Error::io(
                        "Invalid XML: unexpected CDATA section outside root element".to_string(),
                    ));
                }
            }
            Ok(Event::GeneralRef(e)) => {
                if let Some(frame) = stack.last_mut() {
                    let before = frame.text.len();
                    resolve_entity_ref(&e, &mut frame.text)?;
                    add_xml_text_bytes(
                        &mut total_text_bytes,
                        frame.text.len().saturating_sub(before),
                    )?;
                } else {
                    return Err(Error::io(
                        "Invalid XML: unexpected entity reference outside root element".to_string(),
                    ));
                }
            }
            Ok(Event::End(_)) => {
                if let Some(frame) = stack.pop() {
                    let (name, value) = finalize_xml_frame(frame);
                    if let Some(root) = attach_element_value(&mut stack, name, value) {
                        root_value = Some(root);
                    }
                } else {
                    return Err(Error::io(
                        "Invalid XML: unexpected closing tag outside root element".to_string(),
                    ));
                }
            }
            Ok(Event::Eof) => {
                if !stack.is_empty() {
                    return Err(Error::io(
                        "Unexpected EOF: unclosed XML element".to_string(),
                    ));
                }
                break;
            }
            Err(error) => return Err(Error::io(error.to_string())),
            _ => (),
        }
        buffer.clear();
    }

    Ok(root_value.unwrap_or_else(|| json!({})))
}

fn has_leading_zero_int(text: &str) -> bool {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    digits.starts_with('0') && digits.len() > 1
}

fn has_leading_zero_float(text: &str) -> bool {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    digits.starts_with('0') && !digits.starts_with("0.") && digits.len() > 1
}

fn infer_value(text: &str) -> Value {
    let text = text.trim();

    if let Ok(v) = text.parse::<i64>() {
        if has_leading_zero_int(text) {
            return Value::String(text.into());
        }
        return Value::Number(Number::from(v));
    }
    if let Ok(v) = text.parse::<u64>() {
        if has_leading_zero_int(text) {
            return Value::String(text.into());
        }
        return Value::Number(Number::from(v));
    }
    if let Ok(v) = text.parse::<f64>() {
        if has_leading_zero_float(text) {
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

fn value_to_dataframe(value: &Value) -> Result<Option<DataFrame>> {
    match value {
        Value::Object(map) => {
            if map.is_empty() {
                return Ok(None);
            }
            if map.len() > MAX_XML_COLUMNS {
                return Err(Error::io(format!(
                    "XML object column count ({}) exceeds maximum of {MAX_XML_COLUMNS}",
                    map.len()
                )));
            }
            let mut columns = Vec::with_capacity(map.len());
            for (key, val) in map {
                let Some(series) = value_to_single_row_series(PlSmallStr::from(key.as_str()), val)?
                else {
                    return Ok(None);
                };
                columns.push(Column::from(series));
            }
            Ok(DataFrame::new_infer_height(columns).ok())
        }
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
        _ => Ok(None),
    }
}

fn value_to_single_row_series(name: PlSmallStr, value: &Value) -> Result<Option<Series>> {
    match value {
        Value::Null => Ok(Some(Series::new_null(name, 1))),
        Value::Bool(v) => Ok(Some(Series::new(name, &[*v]))),
        Value::Number(num) => {
            if let Some(v) = num.as_i64() {
                Ok(Some(Series::new(name, &[v])))
            } else if let Some(v) = num.as_u64() {
                Ok(Some(Series::new(name, &[v])))
            } else if let Some(v) = num.as_f64() {
                Ok(Some(Series::new(name, &[v])))
            } else {
                Ok(Some(Series::new(name, &[num.to_string()])))
            }
        }
        Value::String(s) => Ok(Some(Series::new(name, &[s.as_str()]))),
        Value::Object(map) => {
            if map.is_empty() {
                return Ok(None);
            }
            if map.len() > MAX_XML_COLUMNS {
                return Err(Error::io(format!(
                    "XML nested object column count ({}) exceeds maximum of {MAX_XML_COLUMNS}",
                    map.len()
                )));
            }
            let mut fields = Vec::with_capacity(map.len());
            for (k, v) in map {
                let Some(series) = value_to_single_row_series(PlSmallStr::from(k.as_str()), v)?
                else {
                    return Ok(None);
                };
                fields.push(series);
            }
            Ok(StructChunked::from_series(name, 1, fields.iter())
                .ok()
                .map(IntoSeries::into_series))
        }
        Value::Array(items) => {
            if items.is_empty() {
                return Ok(None);
            }
            if let Some(objects) = items
                .iter()
                .map(Value::as_object)
                .collect::<Option<Vec<_>>>()
            {
                let Some(df) = json_objects_to_dataframe(&objects)? else {
                    return Ok(None);
                };
                let fields: Vec<Series> = df
                    .columns()
                    .iter()
                    .map(|col| col.as_materialized_series().clone())
                    .collect();
                let Ok(struct_chunked) =
                    StructChunked::from_series(PlSmallStr::EMPTY, df.height(), fields.iter())
                else {
                    return Ok(None);
                };
                return Ok(Some(Series::new(name, &[struct_chunked.into_series()])));
            }
            Ok(None)
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "integer JSON values in mixed int/float columns are promoted to f64"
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
                if col_names.len() > MAX_XML_COLUMNS {
                    return Err(Error::io(format!(
                        "XML table column count exceeds maximum of {MAX_XML_COLUMNS}"
                    )));
                }
            }
        }
    }
    if col_names.is_empty() {
        return Ok(None);
    }
    let dense_cells = objects.len().saturating_mul(col_names.len());
    if dense_cells > MAX_XML_CELLS {
        return Err(Error::io(format!(
            "XML table cell count ({dense_cells}) exceeds maximum of {MAX_XML_CELLS}"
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
    use rsql_driver::{ConnectionExt, QueryResultExt};
    use rsql_driver_test_utils::dataset_url;

    fn xml_file_url(path: &Path) -> String {
        Url::from_file_path(path)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "xml://", 1)
    }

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

        let unlimited_url = format!("{url}?infer_schema_length=0");
        let mut conn = rsql_driver::Driver::connect(&driver, &unlimited_url)
            .await
            .expect("connect unlimited");
        let mut res = conn.query("SELECT * FROM users", ()).await.expect("q1");
        assert!(res.next().await.expect("row").is_some());
        drop(res);
        conn.close().await.expect("close");

        assert!(
            rsql_driver::Driver::connect(&driver, &format!("{url}?ignore_errors=true"))
                .await
                .is_err()
        );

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
        let nested_url = xml_file_url(&tmp);
        let mut conn3 = rsql_driver::Driver::connect(&driver, &nested_url)
            .await
            .expect("nested connect");
        let stem = tmp.file_stem().expect("stem").to_string_lossy();
        let mut res3 = conn3
            .query(&format!("SELECT * FROM {stem}"), ())
            .await
            .expect("nested query");
        assert!(res3.next().await.expect("nested row").is_some());
        drop(res3);
        conn3.close().await.expect("close nested");
        drop(std::fs::remove_file(&tmp));

        // Malformed XML file
        let bad = std::env::temp_dir().join(format!("rsql_xml_bad_{}.xml", std::process::id()));
        std::fs::write(&bad, "<root><unclosed></root>").expect("write bad xml");
        let bad_url = xml_file_url(&bad);
        let err = rsql_driver::Driver::connect(&driver, &bad_url).await;
        drop(std::fs::remove_file(&bad));
        assert!(err.is_err());
    }

    #[test]
    fn test_xml_to_json_edge_cases() {
        // Empty document -> {}, truncated unclosed tag -> Err
        let empty = xml_to_json("").expect("empty");
        assert_eq!(empty, json!({}));
        assert!(xml_to_json("<unclosed>").is_err());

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
        assert_eq!(root.get("selfclose"), Some(&Value::Null));
        let items = root.get("item").expect("items").as_array().expect("arr");
        assert_eq!(items.len(), 3);

        // Malformed XML and malformed attributes
        assert!(xml_to_json("prefix<r>ok</r>").is_err());
        let mut reader = Reader::from_str("</unmatched><r>1</r>");
        reader.config_mut().allow_unmatched_ends = true;
        assert!(xml_reader_to_json(reader).is_err());
        assert!(xml_to_json("<root><a></root>").is_err());
        assert!(xml_to_json("<root a=\"1\" a=\"2\"></root>").is_err());
    }

    #[test]
    fn test_xml_entities_cdata_empty_elements_and_depth_limit() {
        // Entity unescaping in element text and attributes, numeric char refs, CDATA, and self-closing elements
        let xml = r#"<root title="A &amp; B &quot;C&quot;">
            <name>Tom &amp; Jerry &#x26; &#65;</name>
            <desc><![CDATA[Hello <world> & friends]]></desc>
            <self_attr id="42" label="x &lt; y"/>
        </root>"#;
        let val = xml_to_json(xml).expect("parsed");
        let root = val.get("root").expect("root");
        assert_eq!(root.get("@title"), Some(&json!("A & B \"C\"")));
        assert_eq!(root.get("name"), Some(&json!("Tom & Jerry & A")));
        assert_eq!(root.get("desc"), Some(&json!("Hello <world> & friends")));
        assert_eq!(
            root.get("self_attr"),
            Some(&json!({"@id": 42, "@label": "x < y"}))
        );

        // Root-level self-closing element
        let root_empty = xml_to_json(r#"<item id="7"/>"#).expect("root self-closing");
        assert_eq!(root_empty, json!({"item": {"@id": 7}}));

        // Unknown entity reference rejected
        assert!(xml_to_json("<root>&unknown;</root>").is_err());

        // CDATA preserves whitespace and avoids numeric/bool coercion (MEDIUM-28)
        let cdata_xml = "<root><num><![CDATA[  123  ]]></num><flag><![CDATA[true]]></flag></root>";
        let cdata_val = xml_to_json(cdata_xml).expect("cdata parsed");
        assert_eq!(
            cdata_val.get("root").and_then(|r| r.get("num")),
            Some(&json!("  123  "))
        );
        assert_eq!(
            cdata_val.get("root").and_then(|r| r.get("flag")),
            Some(&json!("true"))
        );

        // Deep nesting exceeds MAX_XML_DEPTH cleanly without stack overflow
        let mut deep = String::new();
        for _ in 0..=MAX_XML_DEPTH {
            deep.push_str("<a>");
        }
        for _ in 0..=MAX_XML_DEPTH {
            deep.push_str("</a>");
        }
        let err = xml_to_json(&deep).expect_err("expected depth limit error");
        assert!(err.to_string().contains("nesting depth"));
    }

    #[test]
    fn test_infer_value_variants() {
        assert_eq!(infer_value("0"), json!(0));
        assert_eq!(infer_value("42"), json!(42));
        assert_eq!(infer_value("007"), json!("007"));
        assert_eq!(infer_value("00.5"), json!("00.5"));
        assert_eq!(infer_value("0.5"), json!(0.5));
        assert_eq!(infer_value("0e2"), json!("0e2"));
        assert_eq!(infer_value("-1"), json!(-1));
        assert_eq!(
            infer_value("-9007199254740993"),
            json!(-9_007_199_254_740_993i64)
        );
        assert_eq!(infer_value("+007"), json!("+007"));
        assert_eq!(infer_value("-007"), json!("-007"));
        assert_eq!(infer_value("-0.5"), json!(-0.5));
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
    fn test_value_to_dataframe_and_single_row_series() {
        assert!(value_to_dataframe(&json!({})).expect("ok").is_none());
        assert!(value_to_dataframe(&json!(null)).expect("ok").is_none());
        assert!(value_to_dataframe(&json!(42)).expect("ok").is_none());
        assert!(value_to_dataframe(&json!([1, 2])).expect("ok").is_none());

        assert!(
            value_to_single_row_series("e".into(), &json!({}))
                .expect("ok")
                .is_none()
        );
        assert!(
            value_to_single_row_series("ea".into(), &json!([]))
                .expect("ok")
                .is_none()
        );
        assert!(
            value_to_single_row_series("na".into(), &json!([1, 2]))
                .expect("ok")
                .is_none()
        );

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
        let df = value_to_dataframe(&obj)
            .expect("ok")
            .expect("single row df");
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
        let df2 = value_to_dataframe(&arr_val).expect("ok").expect("array df");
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

        assert!(json_objects_to_dataframe(&[]).expect("ok").is_none());
        let empty_map = Map::new();
        assert!(
            json_objects_to_dataframe(&[&empty_map])
                .expect("ok")
                .is_none()
        );

        // Sparse-key quadratic memory bomb must fail with Err instead of falling back (HIGH-10)
        let sparse_maps: Vec<Map<String, Value>> = (0..=MAX_XML_COLUMNS)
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
    async fn test_xml_cross_row_nested_list_struct_schema_union_rejected() {
        use std::fmt::Write as _;

        // Construct a wide struct with 4,000 keys (under MAX_XML_COLUMNS = 4,096).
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
        assert!(validate_xml_value_limits(&Value::Array(forward_rows), 0).is_err());

        // Reverse order: 2,000 narrow rows followed by 1 wide row.
        let mut reverse_rows = Vec::with_capacity(2_001);
        for _ in 0..2_000 {
            reverse_rows.push(json!({"a": [{}]}));
        }
        reverse_rows.push(json!({"a": [wide_val.clone()]}));
        assert!(validate_xml_value_limits(&Value::Array(reverse_rows), 0).is_err());

        // Nested struct inside nested list (`a[].b.k0..k3999`).
        let mut nested_rows = Vec::with_capacity(2_001);
        nested_rows.push(json!({"a": [{"b": wide_val}]}));
        for _ in 0..2_000 {
            nested_rows.push(json!({"a": [{}]}));
        }
        assert!(validate_xml_value_limits(&Value::Array(nested_rows), 0).is_err());

        // End-to-end XML document triggering cross-row nested `List<Struct>` union via Driver::connect.
        let mut xml = String::from("<root><row><a>");
        for i in 0..4_000 {
            write!(xml, "<k{i}>1</k{i}>").expect("write");
        }
        xml.push_str("</a><a><k0>1</k0></a></row>");
        for _ in 0..1_000 {
            xml.push_str("<row><a><k0>1</k0></a><a><k0>1</k0></a></row>");
        }
        xml.push_str("</root>");

        let path = std::env::temp_dir().join(format!(
            "rsql_xml_nested_list_bomb_{}.xml",
            std::process::id()
        ));
        std::fs::write(&path, &xml).expect("write xml bomb");
        let res = rsql_driver::Driver::connect(&Driver, &xml_file_url(&path)).await;
        drop(std::fs::remove_file(&path));
        assert!(res.is_err());
    }
}
