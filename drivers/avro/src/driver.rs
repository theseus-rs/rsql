use file_type::FileType;
use polars::io::SerReader;
use polars::io::avro::AvroReader;
use polars::prelude::IntoLazy;
use polars_sql::SQLContext;
use rsql_driver::{
    Error, Result, TypedDriver, UrlExtension, open_regular_file, parse_bounded_byte_limit,
};
use rsql_driver_polars::Connection;
use serde_json::Value as JsonValue;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use url::Url;

const DEFAULT_MAX_AVRO_BYTES: u64 = 256 * 1024 * 1024;
const MAX_AVRO_ROWS: usize = 5_000_000;
const MAX_AVRO_COLUMNS: usize = 4_096;
const MAX_AVRO_SCHEMA_NODES: usize = MAX_AVRO_COLUMNS * 4;
const MAX_AVRO_DEPTH: usize = 64;
const MAX_AVRO_FIXED_SIZE: usize = 65_536;
const MAX_AVRO_ENUM_SYMBOLS: usize = 65_536;
const MAX_AVRO_META_ENTRIES: usize = 1024;
const MAX_AVRO_META_BYTES: u64 = 16 * 1024 * 1024;
const AVRO_OCF_MAGIC: &[u8; 4] = b"Obj\x01";

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "avro"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
        let table_name = rsql_driver_polars::get_table_name(&file_name)?;
        let max_bytes = parse_bounded_byte_limit(
            &parsed_url,
            "max_decompressed_bytes",
            DEFAULT_MAX_AVRO_BYTES,
            DEFAULT_MAX_AVRO_BYTES,
        )?;

        #[cfg(not(target_family = "wasm"))]
        let data_frame = tokio::task::spawn_blocking(move || read_avro(&file_name, max_bytes))
            .await
            .map_err(Error::io_from)??;
        #[cfg(target_family = "wasm")]
        let data_frame = read_avro(&file_name, max_bytes)?;

        let context = SQLContext::new();
        context.register(table_name.as_str(), data_frame.lazy());

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type.extensions().contains(&"avro")
    }
}

fn read_avro_varint_opt<R: Read>(reader: &mut R) -> Result<Option<i64>> {
    let mut raw = 0u64;
    let mut shift = 0u32;
    let mut first = true;
    loop {
        let mut byte = [0u8; 1];
        let n = reader.read(&mut byte)?;
        if n == 0 {
            if first {
                return Ok(None);
            }
            return Err(Error::io("Truncated varint in Avro container"));
        }
        first = false;
        let b = byte[0];
        if shift >= 64 || (shift == 63 && b > 1) {
            return Err(Error::io("Overflowing varint in Avro container"));
        }
        raw |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            let signed = (raw >> 1).cast_signed() ^ -(raw & 1).cast_signed();
            return Ok(Some(signed));
        }
        shift += 7;
    }
}

fn read_avro_varint<R: Read>(reader: &mut R) -> Result<i64> {
    read_avro_varint_opt(reader)?
        .ok_or_else(|| Error::io("Unexpected EOF reading varint in Avro container"))
}

#[derive(Debug)]
enum AvroSchemaType {
    Null,
    Boolean,
    Int,
    Long,
    Float,
    Double,
    Bytes,
    DecimalBytes,
    String,
    Fixed(usize),
    Enum(usize),
    Array(Arc<Self>),
    Union(Vec<Arc<Self>>),
    Record(Vec<Arc<Self>>),
}

#[derive(Clone, Debug)]
struct ParsedAvroType {
    ty: Arc<AvroSchemaType>,
    expanded_nodes: usize,
    contains_enum: bool,
}

fn validate_avro_decimal_params(map: &serde_json::Map<String, JsonValue>) -> Result<()> {
    let precision = map
        .get("precision")
        .and_then(JsonValue::as_u64)
        .ok_or_else(|| Error::io("Invalid Avro decimal schema: missing or invalid precision"))?;
    if !(1..=38).contains(&precision) {
        return Err(Error::io(format!(
            "Avro decimal precision ({precision}) must be between 1 and 38"
        )));
    }
    let scale = match map.get("scale") {
        None => 0,
        Some(v) => v
            .as_u64()
            .ok_or_else(|| Error::io("Invalid Avro decimal schema: invalid scale"))?,
    };
    if scale > precision {
        return Err(Error::io(format!(
            "Avro decimal scale ({scale}) cannot exceed precision ({precision})"
        )));
    }
    Ok(())
}

fn validate_avro_field_default(value: &JsonValue, depth: usize) -> Result<()> {
    if depth > MAX_AVRO_DEPTH {
        return Err(Error::io(format!(
            "Avro field default nesting depth exceeds maximum allowed depth of {MAX_AVRO_DEPTH}"
        )));
    }
    match value {
        JsonValue::Object(_) => Err(Error::io(
            "Object default values in Avro record fields are not supported",
        )),
        JsonValue::Array(items) => {
            if items.len() > MAX_AVRO_COLUMNS {
                return Err(Error::io("Invalid Avro field default array length"));
            }
            for item in items {
                validate_avro_field_default(item, depth + 1)?;
            }
            Ok(())
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::String(_) => {
            Ok(())
        }
    }
}

struct AvroSchemaParser {
    named: HashMap<String, ParsedAvroType>,
    in_progress: HashSet<String>,
    total_fields: usize,
    total_expanded_nodes: usize,
}

impl AvroSchemaParser {
    fn new() -> Self {
        Self {
            named: HashMap::new(),
            in_progress: HashSet::new(),
            total_fields: 0,
            total_expanded_nodes: 0,
        }
    }

    fn resolve_name(name: &str, namespace: Option<&str>) -> String {
        if name.contains('.') {
            name.to_string()
        } else if let Some(ns) = namespace.filter(|s| !s.is_empty()) {
            format!("{ns}.{name}")
        } else {
            name.to_string()
        }
    }

    fn charge_nodes(&mut self, nodes: usize) -> Result<()> {
        self.total_expanded_nodes = self.total_expanded_nodes.saturating_add(nodes);
        if self.total_expanded_nodes > MAX_AVRO_SCHEMA_NODES {
            return Err(Error::io(format!(
                "Avro schema expanded node count exceeds maximum allowed limit of {MAX_AVRO_SCHEMA_NODES}"
            )));
        }
        Ok(())
    }

    fn leaf(&mut self, ty: AvroSchemaType) -> Result<ParsedAvroType> {
        self.charge_nodes(1)?;
        let contains_enum = matches!(ty, AvroSchemaType::Enum(_));
        Ok(ParsedAvroType {
            ty: Arc::new(ty),
            expanded_nodes: 1,
            contains_enum,
        })
    }

    #[expect(
        clippy::too_many_lines,
        reason = "parses and validates all Avro schema JSON variants (primitives, records, enums, arrays, fixed, unions) while guarding polars-arrow panic cases"
    )]
    fn parse(
        &mut self,
        value: &JsonValue,
        enclosing_ns: Option<&str>,
        depth: usize,
        allow_enum: bool,
    ) -> Result<ParsedAvroType> {
        if depth > MAX_AVRO_DEPTH {
            return Err(Error::io(format!(
                "Avro schema nesting depth exceeds maximum allowed depth of {MAX_AVRO_DEPTH}"
            )));
        }
        match value {
            JsonValue::String(s) => match s.as_str() {
                "null" => self.leaf(AvroSchemaType::Null),
                "boolean" => self.leaf(AvroSchemaType::Boolean),
                "int" => self.leaf(AvroSchemaType::Int),
                "long" => self.leaf(AvroSchemaType::Long),
                "float" => self.leaf(AvroSchemaType::Float),
                "double" => self.leaf(AvroSchemaType::Double),
                "bytes" => self.leaf(AvroSchemaType::Bytes),
                "string" => self.leaf(AvroSchemaType::String),
                other => {
                    let full = Self::resolve_name(other, enclosing_ns);
                    if self.in_progress.contains(&full) || self.in_progress.contains(other) {
                        return Err(Error::io(format!(
                            "Cyclic Avro named schema reference '{other}' is not supported"
                        )));
                    }
                    let entry = self
                        .named
                        .get(&full)
                        .or_else(|| self.named.get(other))
                        .cloned()
                        .ok_or_else(|| {
                            Error::io(format!("Unknown Avro schema type reference '{other}'"))
                        })?;
                    if !allow_enum && entry.contains_enum {
                        return Err(Error::io(
                            "Avro 'enum' type is only supported as a non-nullable top-level record field",
                        ));
                    }
                    self.charge_nodes(entry.expanded_nodes)?;
                    Ok(entry)
                }
            },
            JsonValue::Array(items) => {
                if items.is_empty() || items.len() > MAX_AVRO_COLUMNS {
                    return Err(Error::io("Invalid Avro union schema branch count"));
                }
                self.charge_nodes(1)?;
                let mut branches = Vec::with_capacity(items.len());
                let mut expanded_nodes = 1usize;
                for item in items {
                    let parsed = self.parse(item, enclosing_ns, depth + 1, false)?;
                    expanded_nodes = expanded_nodes.saturating_add(parsed.expanded_nodes);
                    if expanded_nodes > MAX_AVRO_SCHEMA_NODES {
                        return Err(Error::io(format!(
                            "Avro schema expanded node count exceeds maximum allowed limit of {MAX_AVRO_SCHEMA_NODES}"
                        )));
                    }
                    branches.push(parsed.ty);
                }
                // `polars-arrow` only supports nullable unions of the form `["null", T]` / `[T, "null"]`.
                // Non-nullable or multi-branch unions map to `ArrowDataType::Union`, which fails
                // deserialization or panics during Polars schema conversion.
                let null_branches = branches
                    .iter()
                    .filter(|b| matches!(b.as_ref(), AvroSchemaType::Null))
                    .count();
                let has_nested_union = branches
                    .iter()
                    .any(|b| matches!(b.as_ref(), AvroSchemaType::Union(_)));
                if branches.len() != 2 || null_branches != 1 || has_nested_union {
                    return Err(Error::io(
                        "Only 2-branch nullable Avro unions (['null', T]) are supported",
                    ));
                }
                Ok(ParsedAvroType {
                    ty: Arc::new(AvroSchemaType::Union(branches)),
                    expanded_nodes,
                    contains_enum: false,
                })
            }
            JsonValue::Object(map) => {
                let type_val = map
                    .get("type")
                    .ok_or_else(|| Error::io("Invalid Avro schema object: missing 'type'"))?;
                let logical_type = map.get("logicalType").and_then(JsonValue::as_str);
                if logical_type == Some("duration") {
                    return Err(Error::io("Avro 'duration' logical type is not supported"));
                }
                let Some(type_str) = type_val.as_str() else {
                    return self.parse(type_val, enclosing_ns, depth + 1, allow_enum);
                };
                let obj_ns = map
                    .get("namespace")
                    .and_then(JsonValue::as_str)
                    .or(enclosing_ns);
                match type_str {
                    "null" => self.leaf(AvroSchemaType::Null),
                    "boolean" => self.leaf(AvroSchemaType::Boolean),
                    "int" => self.leaf(AvroSchemaType::Int),
                    "long" => self.leaf(AvroSchemaType::Long),
                    "float" => self.leaf(AvroSchemaType::Float),
                    "double" => self.leaf(AvroSchemaType::Double),
                    "string" => self.leaf(AvroSchemaType::String),
                    "bytes" => {
                        if logical_type == Some("decimal") {
                            validate_avro_decimal_params(map)?;
                            self.leaf(AvroSchemaType::DecimalBytes)
                        } else {
                            self.leaf(AvroSchemaType::Bytes)
                        }
                    }
                    "fixed" => {
                        let size_u64 = map
                            .get("size")
                            .and_then(JsonValue::as_u64)
                            .ok_or_else(|| Error::io("Invalid Avro fixed schema: missing size"))?;
                        let size = usize::try_from(size_u64)
                            .map_err(|_err| Error::io("Oversized Avro fixed schema size"))?;
                        if size == 0 || size > MAX_AVRO_FIXED_SIZE {
                            return Err(Error::io(format!(
                                "Avro fixed type size ({size} bytes) must be between 1 and {MAX_AVRO_FIXED_SIZE} bytes"
                            )));
                        }
                        if logical_type == Some("decimal") {
                            if !(1..=16).contains(&size) {
                                return Err(Error::io(format!(
                                    "Avro decimal fixed size ({size} bytes) must be between 1 and 16 bytes"
                                )));
                            }
                            validate_avro_decimal_params(map)?;
                        }
                        let parsed = self.leaf(AvroSchemaType::Fixed(size))?;
                        if let Some(name) = map.get("name").and_then(JsonValue::as_str) {
                            let full = Self::resolve_name(name, obj_ns);
                            self.named.insert(full, parsed.clone());
                            self.named.insert(name.to_string(), parsed.clone());
                        }
                        Ok(parsed)
                    }
                    "enum" => {
                        if !allow_enum {
                            return Err(Error::io(
                                "Avro 'enum' type is only supported as a non-nullable top-level record field",
                            ));
                        }
                        let symbols = map
                            .get("symbols")
                            .and_then(JsonValue::as_array)
                            .ok_or_else(|| {
                                Error::io("Invalid Avro enum schema: missing symbols")
                            })?;
                        if symbols.is_empty() || symbols.len() > MAX_AVRO_ENUM_SYMBOLS {
                            return Err(Error::io("Invalid Avro enum symbol count"));
                        }
                        let parsed = self.leaf(AvroSchemaType::Enum(symbols.len()))?;
                        if let Some(name) = map.get("name").and_then(JsonValue::as_str) {
                            let full = Self::resolve_name(name, obj_ns);
                            self.named.insert(full, parsed.clone());
                            self.named.insert(name.to_string(), parsed.clone());
                        }
                        Ok(parsed)
                    }
                    "array" => {
                        let items = map
                            .get("items")
                            .ok_or_else(|| Error::io("Invalid Avro array schema: missing items"))?;
                        self.charge_nodes(1)?;
                        let inner = self.parse(items, obj_ns, depth + 1, false)?;
                        let expanded_nodes = 1usize.saturating_add(inner.expanded_nodes);
                        Ok(ParsedAvroType {
                            ty: Arc::new(AvroSchemaType::Array(inner.ty)),
                            expanded_nodes,
                            contains_enum: inner.contains_enum,
                        })
                    }
                    "map" => Err(Error::io("Avro 'map' schema type is not supported")),
                    "record" => {
                        let fields_arr = map
                            .get("fields")
                            .and_then(JsonValue::as_array)
                            .ok_or_else(|| {
                                Error::io("Invalid Avro record schema: missing fields")
                            })?;
                        if fields_arr.len() > MAX_AVRO_COLUMNS {
                            return Err(Error::io(format!(
                                "Avro record field count ({}) exceeds maximum allowed limit of {MAX_AVRO_COLUMNS}",
                                fields_arr.len()
                            )));
                        }
                        self.charge_nodes(1)?;
                        let raw_name = map.get("name").and_then(JsonValue::as_str);
                        let full_name = raw_name.map(|n| Self::resolve_name(n, obj_ns));
                        if let Some(f) = &full_name {
                            self.in_progress.insert(f.clone());
                        }
                        let field_allows_enum = depth == 0;
                        let mut field_names: HashSet<&str> =
                            HashSet::with_capacity(fields_arr.len());
                        let mut fields = Vec::with_capacity(fields_arr.len());
                        let mut expanded_nodes = 1usize;
                        let mut contains_enum = false;
                        for field in fields_arr {
                            self.total_fields = self.total_fields.saturating_add(1);
                            if self.total_fields > MAX_AVRO_COLUMNS {
                                return Err(Error::io(format!(
                                    "Avro schema total field count exceeds maximum allowed limit of {MAX_AVRO_COLUMNS}"
                                )));
                            }
                            let field_name = field
                                .get("name")
                                .and_then(JsonValue::as_str)
                                .ok_or_else(|| {
                                    Error::io("Invalid Avro record field: missing name")
                                })?;
                            if !field_names.insert(field_name) {
                                return Err(Error::io(format!(
                                    "Duplicate field name '{field_name}' in Avro record schema"
                                )));
                            }
                            if let Some(default_val) = field.get("default") {
                                validate_avro_field_default(default_val, 0)?;
                            }
                            let field_type = field.get("type").ok_or_else(|| {
                                Error::io("Invalid Avro record field: missing type")
                            })?;
                            let parsed_field =
                                self.parse(field_type, obj_ns, depth + 1, field_allows_enum)?;
                            expanded_nodes =
                                expanded_nodes.saturating_add(parsed_field.expanded_nodes);
                            if expanded_nodes > MAX_AVRO_SCHEMA_NODES {
                                return Err(Error::io(format!(
                                    "Avro schema expanded node count exceeds maximum allowed limit of {MAX_AVRO_SCHEMA_NODES}"
                                )));
                            }
                            contains_enum |= parsed_field.contains_enum;
                            fields.push(parsed_field.ty);
                        }
                        let parsed = ParsedAvroType {
                            ty: Arc::new(AvroSchemaType::Record(fields)),
                            expanded_nodes,
                            contains_enum,
                        };
                        if let Some(f) = full_name {
                            self.in_progress.remove(&f);
                            self.named.insert(f, parsed.clone());
                        }
                        if let Some(n) = raw_name {
                            self.named.insert(n.to_string(), parsed.clone());
                        }
                        Ok(parsed)
                    }
                    other => Err(Error::io(format!(
                        "Unsupported Avro schema object type '{other}'"
                    ))),
                }
            }
            _ => Err(Error::io("Invalid Avro schema JSON node")),
        }
    }
}

fn estimated_prealloc_bytes_per_row(schema: &AvroSchemaType) -> u64 {
    match schema {
        AvroSchemaType::Null => 0,
        AvroSchemaType::Boolean => 1,
        AvroSchemaType::Int | AvroSchemaType::Float | AvroSchemaType::Enum(_) => 4,
        AvroSchemaType::Long
        | AvroSchemaType::Double
        | AvroSchemaType::Bytes
        | AvroSchemaType::String
        | AvroSchemaType::Array(_) => 8,
        AvroSchemaType::DecimalBytes => 16,
        AvroSchemaType::Fixed(size) => u64::try_from(*size).unwrap_or(u64::MAX).max(1),
        AvroSchemaType::Union(branches) => {
            let max_branch = branches
                .iter()
                .map(|branch| estimated_prealloc_bytes_per_row(branch.as_ref()))
                .max()
                .unwrap_or(0);
            1u64.saturating_add(max_branch)
        }
        AvroSchemaType::Record(fields) => fields
            .iter()
            .fold(0u64, |acc, f| {
                acc.saturating_add(estimated_prealloc_bytes_per_row(f.as_ref()))
            })
            .max(1),
    }
}

fn read_slice_zigzag(slice: &mut &[u8]) -> Result<i64> {
    let mut raw = 0u64;
    let mut shift = 0u32;
    loop {
        let Some((&b, rest)) = slice.split_first() else {
            return Err(Error::io("Truncated varint in Avro block data"));
        };
        *slice = rest;
        if shift >= 64 || (shift == 63 && b > 1) {
            return Err(Error::io("Overflowing varint in Avro block data"));
        }
        raw |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Ok((raw >> 1).cast_signed() ^ -(raw & 1).cast_signed());
        }
        shift += 7;
    }
}

fn take_slice<'a>(slice: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    if slice.len() < len {
        return Err(Error::io(
            "Truncated Avro block: declared value length exceeds remaining block bytes",
        ));
    }
    let (head, tail) = slice.split_at(len);
    *slice = tail;
    Ok(head)
}

#[expect(
    clippy::too_many_lines,
    reason = "validates binary Avro values across all schema variants before handing blocks to polars-arrow"
)]
fn validate_avro_value(
    schema: &AvroSchemaType,
    slice: &mut &[u8],
    depth: usize,
    total_elements: &mut u64,
    remaining_prealloc: &mut u64,
) -> Result<()> {
    if depth > MAX_AVRO_DEPTH {
        return Err(Error::io(format!(
            "Avro data nesting depth exceeds maximum allowed depth of {MAX_AVRO_DEPTH}"
        )));
    }
    match schema {
        AvroSchemaType::Null => Ok(()),
        AvroSchemaType::Boolean => {
            let _ = take_slice(slice, 1)?;
            Ok(())
        }
        AvroSchemaType::Int => {
            let val = read_slice_zigzag(slice)?;
            if i32::try_from(val).is_err() {
                return Err(Error::io("Avro int value out of 32-bit range"));
            }
            Ok(())
        }
        AvroSchemaType::Long => {
            let _ = read_slice_zigzag(slice)?;
            Ok(())
        }
        AvroSchemaType::Float => {
            let _ = take_slice(slice, 4)?;
            Ok(())
        }
        AvroSchemaType::Double => {
            let _ = take_slice(slice, 8)?;
            Ok(())
        }
        AvroSchemaType::Bytes => {
            let len_i64 = read_slice_zigzag(slice)?;
            let len = usize::try_from(len_i64)
                .map_err(|_err| Error::io("Negative or oversized Avro bytes length"))?;
            let _ = take_slice(slice, len)?;
            Ok(())
        }
        AvroSchemaType::DecimalBytes => {
            let len_i64 = read_slice_zigzag(slice)?;
            let len = usize::try_from(len_i64)
                .map_err(|_err| Error::io("Negative or oversized Avro decimal length"))?;
            if !(1..=16).contains(&len) {
                return Err(Error::io(format!(
                    "Avro decimal byte length ({len}) must be between 1 and 16 bytes"
                )));
            }
            let _ = take_slice(slice, len)?;
            Ok(())
        }
        AvroSchemaType::String => {
            let len_i64 = read_slice_zigzag(slice)?;
            let len = usize::try_from(len_i64)
                .map_err(|_err| Error::io("Negative or oversized Avro string length"))?;
            let data = take_slice(slice, len)?;
            if std::str::from_utf8(data).is_err() {
                return Err(Error::io("Invalid UTF-8 bytes in Avro string value"));
            }
            Ok(())
        }
        AvroSchemaType::Fixed(size) => {
            let _ = take_slice(slice, *size)?;
            Ok(())
        }
        AvroSchemaType::Enum(symbol_count) => {
            let idx_i64 = read_slice_zigzag(slice)?;
            let idx =
                usize::try_from(idx_i64).map_err(|_err| Error::io("Negative Avro enum index"))?;
            if idx >= *symbol_count {
                return Err(Error::io("Avro enum index out of bounds"));
            }
            Ok(())
        }
        AvroSchemaType::Union(branches) => {
            let idx_i64 = read_slice_zigzag(slice)?;
            let idx = usize::try_from(idx_i64)
                .map_err(|_err| Error::io("Negative Avro union branch index"))?;
            let branch = branches
                .get(idx)
                .ok_or_else(|| Error::io("Avro union branch index out of bounds"))?;
            validate_avro_value(
                branch.as_ref(),
                slice,
                depth + 1,
                total_elements,
                remaining_prealloc,
            )
        }
        AvroSchemaType::Record(fields) => {
            for field in fields {
                validate_avro_value(
                    field.as_ref(),
                    slice,
                    depth + 1,
                    total_elements,
                    remaining_prealloc,
                )?;
            }
            Ok(())
        }
        AvroSchemaType::Array(inner) => {
            let max_elems = u64::try_from(MAX_AVRO_ROWS).unwrap_or(u64::MAX);
            let inner_prealloc = estimated_prealloc_bytes_per_row(inner.as_ref());
            loop {
                let raw_count = read_slice_zigzag(slice)?;
                if raw_count == 0 {
                    break;
                }
                let count = if raw_count < 0 {
                    let byte_size = read_slice_zigzag(slice)?;
                    let byte_size_usize = usize::try_from(byte_size)
                        .map_err(|_err| Error::io("Invalid Avro array block byte size"))?;
                    if byte_size_usize > slice.len() {
                        return Err(Error::io("Truncated Avro array block"));
                    }
                    raw_count.unsigned_abs()
                } else {
                    raw_count.cast_unsigned()
                };
                *total_elements = total_elements.saturating_add(count);
                if *total_elements > max_elems {
                    return Err(Error::io(format!(
                        "Avro nested element count exceeds maximum allowed limit of {MAX_AVRO_ROWS}"
                    )));
                }
                let block_prealloc = count.saturating_mul(inner_prealloc);
                if block_prealloc > *remaining_prealloc {
                    return Err(Error::io(
                        "Avro nested array allocation exceeds maximum allowed memory budget",
                    ));
                }
                *remaining_prealloc = remaining_prealloc.saturating_sub(block_prealloc);
                for _ in 0..count {
                    validate_avro_value(
                        inner.as_ref(),
                        slice,
                        depth + 1,
                        total_elements,
                        remaining_prealloc,
                    )?;
                }
            }
            Ok(())
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "bounded raw Snappy block decompressor checking exact output size and back-reference bounds"
)]
fn decompress_snappy_raw_bounded(src: &[u8], max_bytes: u64, out: &mut Vec<u8>) -> Result<()> {
    out.clear();
    let mut pos = 0usize;
    let mut expected_len = 0u64;
    let mut shift = 0u32;
    loop {
        let &b = src
            .get(pos)
            .ok_or_else(|| Error::io("Truncated Snappy length varint in Avro block"))?;
        pos += 1;
        if shift >= 64 || (shift == 63 && b > 1) {
            return Err(Error::io("Overflowing Snappy length varint in Avro block"));
        }
        expected_len |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            break;
        }
        shift += 7;
    }
    if expected_len > max_bytes {
        return Err(Error::io(format!(
            "Avro Snappy block uncompressed length ({expected_len} bytes) exceeds allowed budget ({max_bytes} bytes)"
        )));
    }
    let expected_usize =
        usize::try_from(expected_len).map_err(|_err| Error::io("Snappy block size overflow"))?;
    out.reserve(expected_usize.min(1024 * 1024));

    while pos < src.len() {
        let tag = *src
            .get(pos)
            .ok_or_else(|| Error::io("Truncated Snappy tag in Avro block"))?;
        pos += 1;
        match tag & 0x03 {
            0 => {
                let len_code = usize::from(tag >> 2);
                let lit_len = if len_code < 60 {
                    len_code + 1
                } else {
                    let extra_bytes = len_code - 59;
                    let len_slice =
                        src.get(pos..pos.saturating_add(extra_bytes))
                            .ok_or_else(|| {
                                Error::io("Truncated Snappy literal length in Avro block")
                            })?;
                    pos += extra_bytes;
                    let mut val = 0usize;
                    for (i, &byte) in len_slice.iter().enumerate() {
                        val |= usize::from(byte) << (i * 8);
                    }
                    val.checked_add(1)
                        .ok_or_else(|| Error::io("Snappy literal length overflow"))?
                };
                if out.len().saturating_add(lit_len) > expected_usize {
                    return Err(Error::io("Avro Snappy block exceeds declared length"));
                }
                let lit = src
                    .get(pos..pos.saturating_add(lit_len))
                    .ok_or_else(|| Error::io("Truncated Snappy literal data in Avro block"))?;
                pos += lit_len;
                out.extend_from_slice(lit);
            }
            tag_type => {
                let (copy_len, offset) = match tag_type {
                    1 => {
                        let lo = *src
                            .get(pos)
                            .ok_or_else(|| Error::io("Truncated Snappy copy-1 offset"))?;
                        pos += 1;
                        let len = usize::from((tag >> 2) & 0x07) + 4;
                        let off = (usize::from(tag & 0xe0) << 3) | usize::from(lo);
                        (len, off)
                    }
                    2 => {
                        let [b0, b1]: [u8; 2] = src
                            .get(pos..pos.saturating_add(2))
                            .and_then(|s| s.try_into().ok())
                            .ok_or_else(|| Error::io("Truncated Snappy copy-2 offset"))?;
                        pos += 2;
                        let len = usize::from(tag >> 2) + 1;
                        let off = usize::from(b0) | (usize::from(b1) << 8);
                        (len, off)
                    }
                    3 => {
                        let [b0, b1, b2, b3]: [u8; 4] = src
                            .get(pos..pos.saturating_add(4))
                            .and_then(|s| s.try_into().ok())
                            .ok_or_else(|| Error::io("Truncated Snappy copy-4 offset"))?;
                        pos += 4;
                        let len = usize::from(tag >> 2) + 1;
                        let raw_off = u32::from(b0)
                            | (u32::from(b1) << 8)
                            | (u32::from(b2) << 16)
                            | (u32::from(b3) << 24);
                        let off = usize::try_from(raw_off)
                            .map_err(|_err| Error::io("Snappy copy-4 offset overflow"))?;
                        (len, off)
                    }
                    _ => {
                        return Err(Error::io(
                            "Invalid Snappy copy tag in Avro block".to_string(),
                        ));
                    }
                };
                if offset == 0 || offset > out.len() {
                    return Err(Error::io(
                        "Invalid Snappy back-reference offset in Avro block",
                    ));
                }
                if out.len().saturating_add(copy_len) > expected_usize {
                    return Err(Error::io("Avro Snappy copy exceeds declared length"));
                }
                for _ in 0..copy_len {
                    let src_idx = out.len() - offset;
                    let byte = *out.get(src_idx).ok_or_else(|| {
                        Error::io("Invalid Snappy back-reference index in Avro block")
                    })?;
                    out.push(byte);
                }
            }
        }
    }
    if out.len() != expected_usize {
        return Err(Error::io("Avro Snappy decompressed length mismatch"));
    }
    Ok(())
}

fn decompress_deflate_bounded<R: Read>(reader: R, max_bytes: u64, out: &mut Vec<u8>) -> Result<()> {
    out.clear();
    let mut decoder = flate2::read::DeflateDecoder::new(reader);
    let mut chunk = [0u8; 8192];
    loop {
        let n = decoder
            .read(&mut chunk)
            .map_err(|error| Error::io(format!("Invalid Avro Deflate block: {error}")))?;
        if n == 0 {
            return Ok(());
        }
        let next_len = u64::try_from(out.len().saturating_add(n)).unwrap_or(u64::MAX);
        if next_len > max_bytes {
            return Err(Error::io(format!(
                "Avro Deflate block decompressed size exceeds maximum allowed limit of {max_bytes} bytes"
            )));
        }
        if let Some(slice) = chunk.get(..n) {
            out.extend_from_slice(slice);
        }
    }
}

fn read_avro_header<R: Read>(reader: &mut R) -> Result<(String, [u8; 16], Arc<AvroSchemaType>)> {
    let mut magic = [0u8; 4];
    reader
        .read_exact(&mut magic)
        .map_err(|_err| Error::io("Invalid Avro file: truncated header magic"))?;
    if &magic != AVRO_OCF_MAGIC {
        return Err(Error::io("Invalid Avro file: missing 'Obj\\x01' magic"));
    }

    let mut codec = "null".to_string();
    let mut raw_schema: Option<Vec<u8>> = None;
    let mut entries = 0usize;
    let mut meta_bytes = 0u64;

    loop {
        let raw_count = read_avro_varint(reader)?;
        if raw_count == 0 {
            break;
        }
        // `avro-schema 0.3.0` casts the metadata block count directly via `as usize` and calls
        // `HashMap::reserve(len)`, panicking with capacity overflow on any negative count.
        if raw_count < 0 {
            return Err(Error::io(
                "Negative Avro metadata map block count is not supported",
            ));
        }
        let count_usize = usize::try_from(raw_count)
            .map_err(|_err| Error::io("Oversized Avro metadata block"))?;
        for _ in 0..count_usize {
            entries = entries.saturating_add(1);
            if entries > MAX_AVRO_META_ENTRIES {
                return Err(Error::io(format!(
                    "Avro metadata exceeds maximum entry count of {MAX_AVRO_META_ENTRIES}"
                )));
            }
            let raw_key_len = read_avro_varint(reader)?;
            let key_len = usize::try_from(raw_key_len)
                .map_err(|_err| Error::io("Invalid Avro metadata key length"))?;
            meta_bytes = meta_bytes.saturating_add(u64::try_from(key_len).unwrap_or(u64::MAX));
            if meta_bytes > MAX_AVRO_META_BYTES {
                return Err(Error::io(format!(
                    "Avro metadata exceeds maximum allowed size of {MAX_AVRO_META_BYTES} bytes"
                )));
            }
            let mut key_buf = vec![0u8; key_len];
            reader.read_exact(&mut key_buf)?;
            let key = String::from_utf8(key_buf)
                .map_err(|_err| Error::io("Invalid UTF-8 in Avro metadata key"))?;

            let raw_val_len = read_avro_varint(reader)?;
            let val_len = usize::try_from(raw_val_len)
                .map_err(|_err| Error::io("Invalid Avro metadata value length"))?;
            meta_bytes = meta_bytes.saturating_add(u64::try_from(val_len).unwrap_or(u64::MAX));
            if meta_bytes > MAX_AVRO_META_BYTES {
                return Err(Error::io(format!(
                    "Avro metadata exceeds maximum allowed size of {MAX_AVRO_META_BYTES} bytes"
                )));
            }
            let mut val_buf = vec![0u8; val_len];
            reader.read_exact(&mut val_buf)?;
            if key == "avro.codec" {
                codec = String::from_utf8(val_buf)
                    .map_err(|_err| Error::io("Invalid UTF-8 in Avro codec name"))?;
            } else if key == "avro.schema" && !val_buf.is_empty() {
                raw_schema = Some(val_buf);
            }
        }
    }

    let schema_bytes =
        raw_schema.ok_or_else(|| Error::io("Invalid Avro file: missing 'avro.schema' metadata"))?;
    let schema_json: JsonValue = serde_json::from_slice(&schema_bytes)
        .map_err(|error| Error::io(format!("Invalid Avro schema JSON: {error}")))?;
    let mut parser = AvroSchemaParser::new();
    let schema = parser.parse(&schema_json, None, 0, false)?.ty;

    let mut sync = [0u8; 16];
    reader
        .read_exact(&mut sync)
        .map_err(|_err| Error::io("Invalid Avro file: truncated sync marker"))?;
    Ok((codec, sync, schema))
}

#[expect(
    clippy::too_many_lines,
    reason = "prevalidates Avro header, codecs, bounded block decompression, preallocation budgets, and binary value bounds in one pass"
)]
fn prevalidate_avro_file(file: &mut File, file_len: u64, max_bytes: u64) -> Result<u64> {
    let (codec, sync_marker, schema) = read_avro_header(file)?;
    if !matches!(codec.as_str(), "null" | "deflate" | "snappy") {
        return Err(Error::io(format!("Unsupported Avro codec '{codec}'")));
    }

    let max_rows_u64 = u64::try_from(MAX_AVRO_ROWS).unwrap_or(u64::MAX);
    let prealloc_per_row = estimated_prealloc_bytes_per_row(schema.as_ref());
    let mut total_rows = 0u64;
    let mut total_nested_elements = 0u64;
    let mut remaining_decompressed = max_bytes;
    let mut remaining_prealloc = max_bytes;
    let mut raw_buf: Vec<u8> = Vec::new();
    let mut block_data: Vec<u8> = Vec::new();

    while let Some(block_rows_i64) = read_avro_varint_opt(file)? {
        if block_rows_i64 <= 0 {
            return Err(Error::io("Invalid non-positive row count in Avro block"));
        }
        let block_rows = block_rows_i64.cast_unsigned();
        total_rows = total_rows.saturating_add(block_rows);
        if total_rows > max_rows_u64 {
            return Err(Error::io(format!(
                "Avro file exceeds maximum allowed row count of {MAX_AVRO_ROWS}"
            )));
        }
        // Bound `polars-arrow`'s pre-allocation (`make_mutable(..., block_rows)`) before decoding.
        let est_block_alloc = block_rows.saturating_mul(prealloc_per_row);
        if est_block_alloc > remaining_prealloc {
            return Err(Error::io(format!(
                "Avro block declared row pre-allocation ({est_block_alloc} bytes) exceeds allowed memory budget of {max_bytes} bytes"
            )));
        }
        remaining_prealloc = remaining_prealloc.saturating_sub(est_block_alloc);

        let block_bytes_i64 = read_avro_varint(file)?;
        if block_bytes_i64 < 0 {
            return Err(Error::io("Invalid negative byte size in Avro block"));
        }
        let block_bytes = block_bytes_i64.cast_unsigned();
        let current_pos = file.stream_position()?;
        let block_end = current_pos
            .checked_add(block_bytes)
            .and_then(|end| end.checked_add(16))
            .ok_or_else(|| Error::io("Avro block offset overflow"))?;
        if block_end > file_len {
            return Err(Error::io(
                "Invalid Avro file: block extends past end of file",
            ));
        }

        match codec.as_str() {
            "null" => {
                if block_bytes > remaining_decompressed {
                    return Err(Error::io(format!(
                        "Avro uncompressed data exceeds maximum allowed limit of {max_bytes} bytes"
                    )));
                }
                let block_len_usize = usize::try_from(block_bytes)
                    .map_err(|_err| Error::io("Avro block length overflow"))?;
                block_data.resize(block_len_usize, 0);
                file.read_exact(&mut block_data)?;
                remaining_decompressed = remaining_decompressed.saturating_sub(block_bytes);
            }
            "snappy" => {
                // `avro-schema` slices `&block[block.len() - 4..]` for CRC32; reject < 4 bytes
                // before `AvroReader` can panic with subtraction underflow.
                if block_bytes < 4 {
                    return Err(Error::io(format!(
                        "Invalid Avro Snappy block: length ({block_bytes} bytes) is shorter than 4-byte CRC32 trailer"
                    )));
                }
                let payload_len = usize::try_from(block_bytes - 4)
                    .map_err(|_err| Error::io("Avro Snappy payload length overflow"))?;
                raw_buf.resize(payload_len, 0);
                file.read_exact(&mut raw_buf)?;
                let mut crc_trailer = [0u8; 4];
                file.read_exact(&mut crc_trailer)?;
                decompress_snappy_raw_bounded(&raw_buf, remaining_decompressed, &mut block_data)?;
                let uncompressed_len = u64::try_from(block_data.len()).unwrap_or(u64::MAX);
                remaining_decompressed = remaining_decompressed.saturating_sub(uncompressed_len);
            }
            "deflate" => {
                let block_reader = file.by_ref().take(block_bytes);
                decompress_deflate_bounded(block_reader, remaining_decompressed, &mut block_data)?;
                let uncompressed_len = u64::try_from(block_data.len()).unwrap_or(u64::MAX);
                remaining_decompressed = remaining_decompressed.saturating_sub(uncompressed_len);
                file.seek(SeekFrom::Start(current_pos + block_bytes))?;
            }
            other => {
                return Err(Error::io(format!("Unsupported Avro codec '{other}'")));
            }
        }

        // Validate every record's varint lengths and slice bounds in the uncompressed block before
        // `polars-arrow`'s deserializer performs unchecked `&block[..len]` slicing.
        let mut slice: &[u8] = &block_data;
        for _ in 0..block_rows {
            validate_avro_value(
                schema.as_ref(),
                &mut slice,
                0,
                &mut total_nested_elements,
                &mut remaining_prealloc,
            )?;
        }

        let mut block_sync = [0u8; 16];
        file.read_exact(&mut block_sync)?;
        if block_sync != sync_marker {
            return Err(Error::io("Invalid Avro file: block sync marker mismatch"));
        }
    }

    file.seek(SeekFrom::Start(0))?;
    Ok(total_rows)
}

fn read_avro(file_name: &str, max_bytes: u64) -> Result<polars::frame::DataFrame> {
    let mut file = open_regular_file(Path::new(file_name))?;
    let file_len = file.metadata()?.len();
    if file_len > max_bytes {
        return Err(Error::io(format!(
            "Avro file size ({file_len} bytes) exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }
    let total_rows = prevalidate_avro_file(&mut file, file_len, max_bytes)?;
    if total_rows == 0 {
        // `avro-schema` 0.3.0 panics on 0-block Snappy files (and errors on 0-block Deflate)
        // when calling `decompress_block` on an empty buffer; build the typed empty DataFrame
        // directly from the validated Avro schema header.
        let schema = AvroReader::new(file).schema().map_err(Error::io_from)?;
        return Ok(polars::frame::DataFrame::empty_with_schema(&schema));
    }
    let df = AvroReader::new(file)
        .with_n_rows(Some(MAX_AVRO_ROWS.saturating_add(1)))
        .finish()
        .map_err(Error::io_from)?;
    if df.height() > MAX_AVRO_ROWS {
        return Err(Error::io(format!(
            "Avro file exceeds maximum allowed row count of {MAX_AVRO_ROWS}"
        )));
    }
    let max_bytes_usize = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    if df.estimated_size() > max_bytes_usize {
        return Err(Error::io(format!(
            "Avro decompressed size exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }
    Ok(df)
}

rsql_driver::impl_dyn_driver!(Driver);

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use std::fmt::Write as _;
    use std::io::Write;

    fn write_zigzag(out: &mut Vec<u8>, value: i64) {
        let mut zig = ((value << 1) ^ (value >> 63)).cast_unsigned();
        loop {
            let mut byte = (zig & 0x7f) as u8;
            zig >>= 7;
            if zig != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if zig == 0 {
                break;
            }
        }
    }

    fn build_avro_ocf_with_schema(
        schema: &[u8],
        codec: &str,
        block: Option<(i64, &[u8])>,
    ) -> Vec<u8> {
        let sync = [0x11u8; 16];
        let mut out = Vec::new();
        out.extend_from_slice(AVRO_OCF_MAGIC);
        write_zigzag(&mut out, 2);
        write_zigzag(&mut out, 11);
        out.extend_from_slice(b"avro.schema");
        write_zigzag(&mut out, i64::try_from(schema.len()).unwrap_or(0));
        out.extend_from_slice(schema);
        write_zigzag(&mut out, 10);
        out.extend_from_slice(b"avro.codec");
        write_zigzag(&mut out, i64::try_from(codec.len()).unwrap_or(0));
        out.extend_from_slice(codec.as_bytes());
        write_zigzag(&mut out, 0);
        out.extend_from_slice(&sync);
        if let Some((block_rows, block_payload)) = block {
            write_zigzag(&mut out, block_rows);
            write_zigzag(&mut out, i64::try_from(block_payload.len()).unwrap_or(0));
            out.extend_from_slice(block_payload);
            out.extend_from_slice(&sync);
        }
        out
    }

    fn build_avro_ocf(codec: &str, block_rows: i64, block_payload: &[u8]) -> Vec<u8> {
        let schema = br#"{"type":"record","name":"r","fields":[{"name":"x","type":"int"}]}"#;
        build_avro_ocf_with_schema(schema, codec, Some((block_rows, block_payload)))
    }

    fn run_avro_bytes(
        name: &str,
        bytes: &[u8],
        max_bytes: u64,
    ) -> Result<polars::frame::DataFrame> {
        let path =
            std::env::temp_dir().join(format!("rsql_avro_test_{name}_{}.avro", std::process::id()));
        std::fs::write(&path, bytes)?;
        let res = read_avro(&path.to_string_lossy(), max_bytes);
        drop(std::fs::remove_file(&path));
        res
    }

    #[test]
    fn test_prevalidate_rejects_short_snappy_and_decompression_bombs() {
        // 1. Snappy block < 4 bytes must error cleanly instead of underflow-panicking
        assert!(
            run_avro_bytes(
                "short_snappy",
                &build_avro_ocf("snappy", 1, &[1, 2]),
                1024 * 1024
            )
            .is_err()
        );

        // 2. Deflate decompression bomb rejected before AvroReader runs
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(&vec![0u8; 256 * 1024]).expect("encode");
        let compressed = encoder.finish().expect("finish");
        assert!(
            run_avro_bytes(
                "deflate_bomb",
                &build_avro_ocf("deflate", 1, &compressed),
                16 * 1024
            )
            .is_err()
        );

        // 3. Snappy varint claiming 100 MiB rejected against 16 KiB budget
        // varint 0x80 0x80 0x80 0x32 = 104_857_600 + 4-byte dummy CRC
        assert!(
            run_avro_bytes(
                "snappy_bomb",
                &build_avro_ocf("snappy", 1, &[0x80, 0x80, 0x80, 0x32, 0, 0, 0, 0]),
                16 * 1024
            )
            .is_err()
        );
    }

    #[test]
    fn test_empty_snappy_and_zero_row_block_avro() {
        let schema = br#"{"type":"record","name":"r","fields":[{"name":"x","type":"int"},{"name":"name","type":"string"}]}"#;

        // 1. Valid 0-block Snappy Avro file returns a typed 0-row DataFrame instead of panicking
        let empty_snappy = build_avro_ocf_with_schema(schema, "snappy", None);
        let df = run_avro_bytes("empty_snappy", &empty_snappy, 1024 * 1024)
            .expect("0-block snappy should succeed");
        assert_eq!(df.height(), 0);
        assert_eq!(df.width(), 2);

        // 2. 0-row first block with Snappy codec is rejected cleanly (no panic)
        let zero_row_snappy = build_avro_ocf_with_schema(schema, "snappy", Some((0, &[])));
        assert!(run_avro_bytes("zero_row_snappy", &zero_row_snappy, 1024 * 1024).is_err());
    }

    #[test]
    fn test_rejects_exponential_named_type_dag_schema() {
        // Build a 30-level binary DAG ("Billion Laughs"):
        // R0 = record { v: int }
        // Rk = record { a: R_{k-1}, b: R_{k-1} } for k = 1..=30
        let mut fields_json = String::from(
            r#"{"name":"f0","type":{"type":"record","name":"R0","fields":[{"name":"v","type":"int"}]}}"#,
        );
        for level in 1..=30 {
            let prev = level - 1;
            write!(
                fields_json,
                r#",{{"name":"f{level}","type":{{"type":"record","name":"R{level}","fields":[{{"name":"a","type":"R{prev}"}},{{"name":"b","type":"R{prev}"}}]}}}}"#
            )
            .expect("write schema");
        }
        let schema = format!(r#"{{"type":"record","name":"Root","fields":[{fields_json}]}}"#);
        let schema_json: JsonValue = serde_json::from_str(&schema).expect("valid json");
        let mut parser = AvroSchemaParser::new();
        assert!(parser.parse(&schema_json, None, 0, false).is_err());
    }

    #[test]
    fn test_rejects_unguarded_polars_avro_panic_schemas_and_values() {
        // 1. Unsupported `map` schema
        let map_schema = br#"{"type":"record","name":"r","fields":[{"name":"m","type":{"type":"map","values":"int"}}]}"#;
        let bytes = build_avro_ocf_with_schema(map_schema, "null", None);
        assert!(run_avro_bytes("map_schema", &bytes, 1024 * 1024).is_err());

        // 2. Duplicate field names in a record
        let dup_schema = br#"{"type":"record","name":"r","fields":[{"name":"a","type":"int"},{"name":"a","type":"string"}]}"#;
        let bytes = build_avro_ocf_with_schema(dup_schema, "null", Some((1, &[0, 0])));
        assert!(run_avro_bytes("dup_fields", &bytes, 1024 * 1024).is_err());

        // 3a. Enum inside nullable union
        let enum_union = br#"{"type":"record","name":"r","fields":[{"name":"e","type":["null",{"type":"enum","name":"E","symbols":["A","B"]}]}]}"#;
        let bytes = build_avro_ocf_with_schema(enum_union, "null", Some((1, &[0])));
        assert!(run_avro_bytes("enum_union", &bytes, 1024 * 1024).is_err());

        // 3b. Enum inside array
        let enum_array = br#"{"type":"record","name":"r","fields":[{"name":"e","type":{"type":"array","items":{"type":"enum","name":"E","symbols":["A","B"]}}}]}"#;
        let bytes = build_avro_ocf_with_schema(enum_array, "null", Some((1, &[0])));
        assert!(run_avro_bytes("enum_array", &bytes, 1024 * 1024).is_err());

        // 3c. Enum inside nested record
        let enum_nested = br#"{"type":"record","name":"r","fields":[{"name":"s","type":{"type":"record","name":"Sub","fields":[{"name":"e","type":{"type":"enum","name":"E","symbols":["A","B"]}}]}}]}"#;
        let bytes = build_avro_ocf_with_schema(enum_nested, "null", Some((1, &[0])));
        assert!(run_avro_bytes("enum_nested", &bytes, 1024 * 1024).is_err());

        // 4a. 0-byte fixed decimal schema
        let zero_fixed_dec = br#"{"type":"record","name":"r","fields":[{"name":"d","type":{"type":"fixed","name":"D","size":0,"logicalType":"decimal","precision":1,"scale":0}}]}"#;
        let bytes = build_avro_ocf_with_schema(zero_fixed_dec, "null", Some((1, &[])));
        assert!(run_avro_bytes("zero_fixed_dec", &bytes, 1024 * 1024).is_err());

        // 4b. 0-byte decimal bytes value (zigzag length = 0)
        let zero_bytes_dec = br#"{"type":"record","name":"r","fields":[{"name":"d","type":{"type":"bytes","logicalType":"decimal","precision":4,"scale":2}}]}"#;
        let bytes = build_avro_ocf_with_schema(zero_bytes_dec, "null", Some((1, &[0])));
        assert!(run_avro_bytes("zero_bytes_dec", &bytes, 1024 * 1024).is_err());

        // 5. Fixed duration logical type (both invalid size != 12 and spec size == 12, which
        // converts to Arrow Interval and panics in `polars-core` unless env override is set)
        let bad_duration = br#"{"type":"record","name":"r","fields":[{"name":"d","type":{"type":"fixed","name":"Dur","size":4,"logicalType":"duration"}}]}"#;
        let bytes = build_avro_ocf_with_schema(bad_duration, "null", Some((1, &[1, 2, 3, 4])));
        assert!(run_avro_bytes("bad_duration", &bytes, 1024 * 1024).is_err());

        let duration_12 = br#"{"type":"record","name":"r","fields":[{"name":"d","type":{"type":"fixed","name":"Dur","size":12,"logicalType":"duration"}}]}"#;
        let bytes_empty = build_avro_ocf_with_schema(duration_12, "null", None);
        assert!(run_avro_bytes("duration_12_empty", &bytes_empty, 1024 * 1024).is_err());
        let bytes_row = build_avro_ocf_with_schema(duration_12, "null", Some((1, &[0u8; 12])));
        assert!(run_avro_bytes("duration_12_row", &bytes_row, 1024 * 1024).is_err());

        let nested_duration_12 = br#"{"type":"record","name":"r","fields":[{"name":"d","type":["null",{"type":"fixed","name":"Dur","size":12,"logicalType":"duration"}]}]}"#;
        let bytes_nested = build_avro_ocf_with_schema(nested_duration_12, "null", Some((1, &[0])));
        assert!(run_avro_bytes("nested_duration_12", &bytes_nested, 1024 * 1024).is_err());
    }

    #[test]
    fn test_rejects_nested_array_of_nullable_fixed_prealloc_bomb() {
        let schema = br#"{"type":"record","name":"r","fields":[{"name":"arr","type":{"type":"array","items":["null",{"type":"fixed","name":"F","size":65536}]}}]}"#;
        // 1 row with an array block of 100,000 `null` items (union branch index 0 = 1 byte each -> ~100 KiB on disk,
        // but 6.55 GiB in `MutableFixedSizeBinaryArray::push_null()`).
        let mut payload = Vec::with_capacity(100_016);
        write_zigzag(&mut payload, 100_000);
        payload.resize(payload.len() + 100_000, 0); // 100,000 null union tags (0x00)
        write_zigzag(&mut payload, 0); // end of array
        let ocf = build_avro_ocf_with_schema(schema, "null", Some((1, &payload)));
        assert!(run_avro_bytes("nested_fixed_bomb", &ocf, 16 * 1024 * 1024).is_err());
    }

    #[test]
    fn test_rejects_negative_metadata_block_count_and_object_field_default() {
        // 1. Negative metadata map block count causes `items.reserve(usize::MAX)` panic in avro-schema.
        let schema = br#"{"type":"record","name":"r","fields":[{"name":"x","type":"int"}]}"#;
        let mut entry = Vec::new();
        write_zigzag(&mut entry, 11);
        entry.extend_from_slice(b"avro.schema");
        write_zigzag(&mut entry, i64::try_from(schema.len()).unwrap_or(0));
        entry.extend_from_slice(schema);

        let mut neg_meta = Vec::new();
        neg_meta.extend_from_slice(AVRO_OCF_MAGIC);
        write_zigzag(&mut neg_meta, -1); // negative block count
        write_zigzag(&mut neg_meta, i64::try_from(entry.len()).unwrap_or(0)); // block byte length
        neg_meta.extend_from_slice(&entry);
        write_zigzag(&mut neg_meta, 0);
        neg_meta.extend_from_slice(&[0x22u8; 16]);
        assert!(run_avro_bytes("neg_meta_count", &neg_meta, 1024 * 1024).is_err());

        // 2. Object `"default"` in a record field hits `todo!("{}", other)` in avro-schema.
        let obj_default_schema = br#"{"type":"record","name":"r","fields":[{"name":"x","type":"int","default":{"type":"boom"}}]}"#;
        let bytes = build_avro_ocf_with_schema(obj_default_schema, "null", None);
        assert!(run_avro_bytes("obj_default", &bytes, 1024 * 1024).is_err());

        // 2b. Array containing an object `"default"` also hits `SchemaVisitor::visit_map`.
        let arr_obj_default = br#"{"type":"record","name":"r","fields":[{"name":"x","type":"int","default":[{"type":"boom"}]}]}"#;
        let bytes = build_avro_ocf_with_schema(arr_obj_default, "null", None);
        assert!(run_avro_bytes("arr_obj_default", &bytes, 1024 * 1024).is_err());
    }

    #[test]
    fn test_rejects_invalid_nested_decimal_precision_and_scale() {
        let cases: &[(&str, &[u8])] = &[
            (
                "nested_bytes_dec_p39",
                br#"{"type":"record","name":"r","fields":[{"name":"arr","type":{"type":"array","items":{"type":"bytes","logicalType":"decimal","precision":39,"scale":0}}}]}"#,
            ),
            (
                "nested_bytes_dec_p0",
                br#"{"type":"record","name":"r","fields":[{"name":"arr","type":{"type":"array","items":{"type":"bytes","logicalType":"decimal","precision":0,"scale":0}}}]}"#,
            ),
            (
                "nested_bytes_dec_s_gt_p",
                br#"{"type":"record","name":"r","fields":[{"name":"arr","type":{"type":"array","items":{"type":"bytes","logicalType":"decimal","precision":10,"scale":20}}}]}"#,
            ),
            (
                "nested_fixed_dec_p39",
                br#"{"type":"record","name":"r","fields":[{"name":"arr","type":{"type":"array","items":{"type":"fixed","name":"D","size":16,"logicalType":"decimal","precision":39,"scale":0}}}]}"#,
            ),
            (
                "nested_fixed_dec_s_gt_p",
                br#"{"type":"record","name":"r","fields":[{"name":"arr","type":{"type":"array","items":{"type":"fixed","name":"D","size":16,"logicalType":"decimal","precision":10,"scale":20}}}]}"#,
            ),
        ];

        for &(name, schema) in cases {
            let bytes = build_avro_ocf_with_schema(schema, "null", Some((1, &[0])));
            assert!(
                run_avro_bytes(name, &bytes, 1024 * 1024).is_err(),
                "expected error for {name}"
            );
        }
    }
}
