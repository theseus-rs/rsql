#![expect(
    clippy::little_endian_bytes,
    reason = "ClickHouse RowBinary wire format is explicitly little-endian on all platforms"
)]

use clickhouse::query::BytesCursor;
use indexmap::IndexMap;
use jiff::civil::{Date, DateTime};
use jiff::tz::Offset;
use jiff::{SignedDuration, Timestamp};
use rsql_driver::{
    ChunkCursor, ColumnBatch, ColumnBuffer, ColumnChunk, ColumnInfo, DataType, Error, QueryResult,
    Result, ResultSchema, Row, TypedQueryResult, Value, ValueRef,
};
use rust_decimal::Decimal;
use std::future::Future;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;
use uuid::Uuid;

const CHUNK_ROWS: usize = 1024;
const COMPACT_THRESHOLD: usize = 64 * 1024;
const MAX_HEADER_BYTES: usize = 16 * 1024 * 1024;
const MAX_ROW_BUFFER_BYTES: usize = 64 * 1024 * 1024;
const MAX_CHUNK_BYTES: usize = MAX_ROW_BUFFER_BYTES;
const EPOCH_DATE: Date = Date::constant(1970, 1, 1);
const MAX_COLUMNS: usize = 65_536;
const MAX_CONTAINER_ELEMENTS: usize = 1_000_000;
const MAX_ZERO_WIDTH_ELEMENTS: usize = 65_536;
const MAX_CHUNK_ELEMENTS: usize = 1_000_000;
const MAX_INITIAL_CHUNK_CELLS: usize = 65_536;
const MAX_INITIAL_CAPACITY: usize = 4096;
const MAX_TYPE_DEPTH: usize = 64;
const MAX_FIXED_STRING_LEN: usize = 64 * 1024 * 1024;

fn clickhouse_days_to_date(days: i64) -> Result<Date> {
    EPOCH_DATE
        .checked_add(SignedDuration::from_hours(days * 24))
        .map_err(|error| Error::decode(format!("invalid ClickHouse Date ({days}): {error}")))
}

/// Pre-compiled `ClickHouse` column wire type for zero-allocation `RowBinaryWithNamesAndTypes`
/// decoding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ChType {
    Nothing,
    Bool,
    Int8,
    Int16,
    Int32,
    Int64,
    Int128,
    UInt8,
    UInt16,
    UInt32,
    UInt64,
    UInt128,
    Float32,
    Float64,
    String,
    FixedString(usize),
    Date,
    Date32,
    DateTime,
    DateTimeTz,
    DateTime64(u32),
    DateTime64Tz(u32),
    Uuid,
    Decimal32(u32),
    Decimal64(u32),
    Decimal128(u32),
    Decimal256(u32),
    Enum8(Vec<(i8, String)>),
    Enum16(Vec<(i16, String)>),
    Ipv4,
    Ipv6,
    Nullable(Box<Self>),
    Array(Box<Self>),
    Tuple(Vec<Self>),
    Map(Box<Self>, Box<Self>),
}

impl ChType {
    const fn is_nullable(&self) -> bool {
        matches!(self, Self::Nullable(_))
    }

    fn min_wire_bytes(&self) -> usize {
        match self {
            Self::Nothing
            | Self::Bool
            | Self::Int8
            | Self::UInt8
            | Self::Enum8(_)
            | Self::Nullable(_)
            | Self::String
            | Self::Array(_)
            | Self::Map(_, _) => 1,
            Self::Int16 | Self::UInt16 | Self::Date | Self::Enum16(_) => 2,
            Self::Int32
            | Self::UInt32
            | Self::Float32
            | Self::Date32
            | Self::DateTime
            | Self::DateTimeTz
            | Self::Decimal32(_)
            | Self::Ipv4 => 4,
            Self::Int64
            | Self::UInt64
            | Self::Float64
            | Self::DateTime64(_)
            | Self::DateTime64Tz(_)
            | Self::Decimal64(_) => 8,
            Self::Int128 | Self::UInt128 | Self::Uuid | Self::Decimal128(_) | Self::Ipv6 => 16,
            Self::Decimal256(_) => 32,
            Self::FixedString(len) => *len,
            Self::Tuple(elements) => elements
                .iter()
                .map(Self::min_wire_bytes)
                .fold(0usize, usize::saturating_add),
        }
    }

    /// Returns the number of nested element-budget charges incurred when decoding a single
    /// zero-width value (e.g. `Tuple(FixedString(0), FixedString(0))`), keeping `skip_value` in
    /// exact lockstep with `decode_into_column`/`decode_owned_value`.
    fn zero_width_element_cost(&self) -> usize {
        match self {
            Self::Tuple(elements) => elements.iter().fold(elements.len(), |acc, elem| {
                acc.saturating_add(elem.zero_width_element_cost())
            }),
            _ => 0,
        }
    }

    fn data_type(&self) -> DataType {
        match self {
            Self::Nothing => DataType::Null,
            Self::Bool => DataType::Bool,
            Self::Int8 => DataType::I8,
            Self::Int16 => DataType::I16,
            Self::Int32 => DataType::I32,
            Self::Int64 => DataType::I64,
            Self::Int128 => DataType::I128,
            Self::UInt8 => DataType::U8,
            Self::UInt16 => DataType::U16,
            Self::UInt32 => DataType::U32,
            Self::UInt64 => DataType::U64,
            Self::UInt128 => DataType::U128,
            Self::Float32 => DataType::F32,
            Self::Float64 => DataType::F64,
            Self::String
            | Self::FixedString(_)
            | Self::Decimal256(_)
            | Self::Enum8(_)
            | Self::Enum16(_)
            | Self::Ipv4
            | Self::Ipv6 => DataType::Str,
            Self::Date | Self::Date32 => DataType::Date,
            Self::DateTime | Self::DateTimeTz | Self::DateTime64(_) | Self::DateTime64Tz(_) => {
                DataType::DateTime
            }
            Self::Uuid => DataType::Uuid,
            Self::Decimal32(_) | Self::Decimal64(_) | Self::Decimal128(_) => DataType::Decimal,
            Self::Nullable(inner) => inner.data_type(),
            Self::Array(_) | Self::Tuple(_) => DataType::Array,
            Self::Map(_, _) => DataType::Map,
        }
    }
}

/// Splits a parameterized `ClickHouse` type like `Array(Int8)` or `Nullable(String)` into
/// `(Some("Array"), "Int8")`, or `(None, "Int32")` for bare scalar types.
pub(crate) fn parse_column_type(column_type: &str) -> (Option<&str>, &str) {
    let trimmed = column_type.trim();
    if let Some(start) = trimmed.find('(')
        && let Some(end) = trimmed.rfind(')')
        && end > start
    {
        let container = trimmed.get(..start).unwrap_or_default().trim();
        let inner = trimmed.get(start + 1..end).unwrap_or_default().trim();
        return (Some(container), inner);
    }
    (None, trimmed)
}

pub(crate) fn parse_ch_type(type_str: &str) -> Result<ChType> {
    parse_ch_type_depth(type_str, 0)
}

fn validate_decimal_scale(scale: u32, max_scale: u32, name: &str) -> Result<u32> {
    if scale > max_scale {
        return Err(Error::decode(format!(
            "invalid {name} scale {scale}: maximum supported scale is {max_scale}"
        )));
    }
    Ok(scale)
}

#[expect(
    clippy::too_many_lines,
    reason = "ClickHouse type parser handles all primitive, parametric, and container types"
)]
fn parse_ch_type_depth(type_str: &str, depth: usize) -> Result<ChType> {
    if depth > MAX_TYPE_DEPTH {
        return Err(Error::decode(format!(
            "ClickHouse type nesting exceeds maximum depth ({MAX_TYPE_DEPTH}): {type_str}"
        )));
    }
    let (container, inner) = parse_column_type(type_str);
    match (container, inner) {
        (Some("LowCardinality"), inner) => parse_ch_type_depth(inner, depth + 1),
        (Some("Nullable"), inner) => Ok(ChType::Nullable(Box::new(parse_ch_type_depth(
            inner,
            depth + 1,
        )?))),
        (Some("Array"), inner) => Ok(ChType::Array(Box::new(parse_ch_type_depth(
            inner,
            depth + 1,
        )?))),
        (Some("FixedString"), len_str) => {
            let len: usize = len_str.parse().map_err(|error| {
                Error::decode(format!("invalid FixedString length '{len_str}': {error}"))
            })?;
            if len > MAX_FIXED_STRING_LEN {
                return Err(Error::decode(format!(
                    "FixedString length {len} exceeds maximum supported length ({MAX_FIXED_STRING_LEN})"
                )));
            }
            Ok(ChType::FixedString(len))
        }
        (Some("DateTime"), tz) => {
            if tz.trim().is_empty() {
                Ok(ChType::DateTime)
            } else {
                Ok(ChType::DateTimeTz)
            }
        }
        (Some("DateTime64"), args) => parse_datetime64_type(args),
        (Some("Decimal32"), scale_str) => {
            let scale = parse_u32_arg(scale_str, "Decimal32")?;
            Ok(ChType::Decimal32(validate_decimal_scale(
                scale,
                9,
                "Decimal32",
            )?))
        }
        (Some("Decimal64"), scale_str) => {
            let scale = parse_u32_arg(scale_str, "Decimal64")?;
            Ok(ChType::Decimal64(validate_decimal_scale(
                scale,
                18,
                "Decimal64",
            )?))
        }
        (Some("Decimal128"), scale_str) => {
            let scale = parse_u32_arg(scale_str, "Decimal128")?;
            Ok(ChType::Decimal128(validate_decimal_scale(
                scale,
                38,
                "Decimal128",
            )?))
        }
        (Some("Decimal256"), scale_str) => {
            let scale = parse_u32_arg(scale_str, "Decimal256")?;
            Ok(ChType::Decimal256(validate_decimal_scale(
                scale,
                76,
                "Decimal256",
            )?))
        }
        (Some("Decimal"), args) => parse_decimal_type(args),
        (Some("Map"), args) => {
            let parts = split_top_level_args(args);
            if parts.len() != 2 {
                return Err(Error::decode(format!(
                    "invalid ClickHouse Map type: {type_str}"
                )));
            }
            let key_type =
                parse_ch_type_depth(parts.first().copied().unwrap_or_default(), depth + 1)?;
            let val_type =
                parse_ch_type_depth(parts.get(1).copied().unwrap_or_default(), depth + 1)?;
            Ok(ChType::Map(Box::new(key_type), Box::new(val_type)))
        }
        (Some("Tuple"), args) => {
            let parts = split_top_level_args(args);
            let mut types = Vec::with_capacity(parts.len());
            for part in parts {
                types.push(parse_ch_type_depth(
                    strip_named_tuple_field(part),
                    depth + 1,
                )?);
            }
            Ok(ChType::Tuple(types))
        }
        (Some("Enum8"), args) => Ok(ChType::Enum8(parse_enum8_entries(args)?)),
        (Some("Enum16"), args) => Ok(ChType::Enum16(parse_enum16_entries(args)?)),
        (Some("SimpleAggregateFunction"), args) => {
            let parts = split_top_level_args(args);
            let inner = parts.get(1).copied().ok_or_else(|| {
                Error::decode(format!("invalid SimpleAggregateFunction: {type_str}"))
            })?;
            parse_ch_type_depth(inner, depth + 1)
        }
        (None, name) => parse_scalar_ch_type(name, type_str),
        _ => Err(Error::decode(format!(
            "unsupported ClickHouse type: {type_str}"
        ))),
    }
}

fn parse_datetime64_type(args: &str) -> Result<ChType> {
    let parts = split_top_level_args(args);
    let precision_str = parts.first().copied().unwrap_or("3").trim();
    let precision: u32 = precision_str.parse().map_err(|error| {
        Error::decode(format!(
            "invalid DateTime64 precision '{precision_str}': {error}"
        ))
    })?;
    if precision > 9 {
        return Err(Error::decode(format!(
            "unsupported DateTime64 precision: {precision}"
        )));
    }
    if parts.len() >= 2 {
        Ok(ChType::DateTime64Tz(precision))
    } else {
        Ok(ChType::DateTime64(precision))
    }
}

fn parse_decimal_type(args: &str) -> Result<ChType> {
    let parts = split_top_level_args(args);
    let precision = parse_u32_arg(parts.first().copied().unwrap_or_default(), "Decimal")?;
    let scale = parse_u32_arg(parts.get(1).copied().unwrap_or_default(), "Decimal")?;
    if scale > precision {
        return Err(Error::decode(format!(
            "invalid ClickHouse Decimal({precision}, {scale}): scale exceeds precision"
        )));
    }
    match precision {
        1..=9 => Ok(ChType::Decimal32(scale)),
        10..=18 => Ok(ChType::Decimal64(scale)),
        19..=38 => Ok(ChType::Decimal128(scale)),
        39..=76 => Ok(ChType::Decimal256(scale)),
        _ => Err(Error::decode(format!(
            "invalid ClickHouse Decimal precision: {precision}"
        ))),
    }
}

fn parse_scalar_ch_type(name: &str, type_str: &str) -> Result<ChType> {
    match name {
        "Nothing" => Ok(ChType::Nothing),
        "Bool" => Ok(ChType::Bool),
        "Int8" => Ok(ChType::Int8),
        "Int16" => Ok(ChType::Int16),
        "Int32" => Ok(ChType::Int32),
        "Int64" => Ok(ChType::Int64),
        "Int128" => Ok(ChType::Int128),
        "UInt8" => Ok(ChType::UInt8),
        "UInt16" => Ok(ChType::UInt16),
        "UInt32" => Ok(ChType::UInt32),
        "UInt64" => Ok(ChType::UInt64),
        "UInt128" => Ok(ChType::UInt128),
        "Float32" => Ok(ChType::Float32),
        "Float64" => Ok(ChType::Float64),
        "String" => Ok(ChType::String),
        "Date" => Ok(ChType::Date),
        "Date32" => Ok(ChType::Date32),
        "DateTime" => Ok(ChType::DateTime),
        "UUID" => Ok(ChType::Uuid),
        "IPv4" => Ok(ChType::Ipv4),
        "IPv6" => Ok(ChType::Ipv6),
        _ => Err(Error::decode(format!(
            "unsupported ClickHouse type: {type_str}"
        ))),
    }
}

fn parse_u32_arg(raw: &str, name: &str) -> Result<u32> {
    raw.trim()
        .parse()
        .map_err(|error| Error::decode(format!("invalid {name} argument '{raw}': {error}")))
}

fn strip_named_tuple_field(part: &str) -> &str {
    let trimmed = part.trim();
    // Named tuple elements may use backtick- or double-quoted identifiers containing spaces, e.g.
    // `` `my field` Int32 `` or `"my field" String`.
    for quote in ['`', '"'] {
        if let Some(rest) = trimmed.strip_prefix(quote) {
            let bytes = rest.as_bytes();
            let qbyte = quote as u8;
            let mut idx = 0usize;
            while let Some(&b) = bytes.get(idx) {
                if b == b'\\' && idx + 1 < bytes.len() {
                    idx += 2;
                    continue;
                }
                if b == qbyte {
                    if bytes.get(idx + 1) == Some(&qbyte) {
                        idx += 2;
                        continue;
                    }
                    if let Some(after) = rest.get(idx + 1..) {
                        let type_part = after.trim();
                        if !type_part.is_empty() {
                            return type_part;
                        }
                    }
                    break;
                }
                idx += 1;
            }
            return trimmed;
        }
    }
    // Unquoted named tuple elements look like `field_name Type`; if the first token contains '('
    // it is already a parameterized type.
    if let Some((first, rest)) = trimmed.split_once(char::is_whitespace)
        && !first.contains('(')
        && !rest.trim().is_empty()
    {
        return rest.trim();
    }
    trimmed
}

fn split_top_level_args(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut active_quote: Option<u8> = None;
    let mut start = 0usize;
    let bytes = input.as_bytes();
    let mut idx = 0usize;

    while let Some(&b) = bytes.get(idx) {
        if let Some(quote) = active_quote {
            if b == b'\\' && idx + 1 < bytes.len() {
                idx += 2;
                continue;
            }
            if b == quote {
                if bytes.get(idx + 1) == Some(&quote) {
                    idx += 2;
                    continue;
                }
                active_quote = None;
            }
            idx += 1;
            continue;
        }
        match b {
            b'\'' | b'`' | b'"' => active_quote = Some(b),
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                if let Some(slice) = input.get(start..idx) {
                    parts.push(slice.trim());
                }
                start = idx + 1;
            }
            _ => {}
        }
        idx += 1;
    }
    let tail = input.get(start..).unwrap_or_default().trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn parse_enum8_entries(args: &str) -> Result<Vec<(i8, String)>> {
    let mut entries = Vec::new();
    for part in split_top_level_args(args) {
        let (label, value_str) = split_enum_entry(part)?;
        let value: i8 = value_str.parse().map_err(|error| {
            Error::decode(format!("invalid Enum8 value '{value_str}': {error}"))
        })?;
        entries.push((value, label));
    }
    Ok(entries)
}

fn parse_enum16_entries(args: &str) -> Result<Vec<(i16, String)>> {
    let mut entries = Vec::new();
    for part in split_top_level_args(args) {
        let (label, value_str) = split_enum_entry(part)?;
        let value: i16 = value_str.parse().map_err(|error| {
            Error::decode(format!("invalid Enum16 value '{value_str}': {error}"))
        })?;
        entries.push((value, label));
    }
    Ok(entries)
}

fn split_enum_entry(entry: &str) -> Result<(String, &str)> {
    let (raw_label, raw_val) = entry
        .rsplit_once('=')
        .ok_or_else(|| Error::decode(format!("invalid ClickHouse Enum entry: {entry}")))?;
    let trimmed = raw_label.trim();
    let unquoted = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .unwrap_or(trimmed)
        .replace("\\'", "'")
        .replace("\\\\", "\\");
    Ok((unquoted, raw_val.trim()))
}

#[derive(Debug)]
enum ReadErr {
    NeedMore,
    ChunkBudgetExceeded(String),
    Malformed(String),
}

fn read_varint(buf: &[u8], pos: &mut usize) -> std::result::Result<u64, ReadErr> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *buf.get(*pos).ok_or(ReadErr::NeedMore)?;
        *pos += 1;
        if shift >= 64 || (shift == 63 && byte > 1) {
            return Err(ReadErr::Malformed("LEB128 varint overflow".to_string()));
        }
        value |= u64::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

fn read_len(buf: &[u8], pos: &mut usize) -> std::result::Result<usize, ReadErr> {
    checked_len(read_varint(buf, pos)?)
}

fn checked_len<T: TryFrom<u64>>(raw: u64) -> std::result::Result<T, ReadErr>
where
    T::Error: std::fmt::Display,
{
    T::try_from(raw).map_err(|error| {
        ReadErr::Malformed(format!(
            "length {raw} overflows {}: {error}",
            std::any::type_name::<T>()
        ))
    })
}

fn read_bytes<'a>(
    buf: &'a [u8],
    pos: &mut usize,
    len: usize,
) -> std::result::Result<&'a [u8], ReadErr> {
    let end = pos
        .checked_add(len)
        .ok_or_else(|| ReadErr::Malformed("byte slice length overflow".to_string()))?;
    let slice = buf.get(*pos..end).ok_or(ReadErr::NeedMore)?;
    *pos = end;
    Ok(slice)
}

fn read_exact<const N: usize>(
    buf: &[u8],
    pos: &mut usize,
) -> std::result::Result<[u8; N], ReadErr> {
    let mut bytes = [0u8; N];
    bytes.copy_from_slice(read_bytes(buf, pos, N)?);
    Ok(bytes)
}

fn read_str<'a>(buf: &'a [u8], pos: &mut usize) -> std::result::Result<&'a str, ReadErr> {
    let len = read_len(buf, pos)?;
    let bytes = read_bytes(buf, pos, len)?;
    std::str::from_utf8(bytes)
        .map_err(|error| ReadErr::Malformed(format!("invalid UTF-8 string: {error}")))
}

fn validate_container_count(
    count: usize,
    elem_min_bytes: usize,
    remaining_bytes: usize,
    kind: &str,
) -> std::result::Result<(), ReadErr> {
    if count > MAX_CONTAINER_ELEMENTS {
        return Err(ReadErr::Malformed(format!(
            "ClickHouse {kind} element count {count} exceeds maximum ({MAX_CONTAINER_ELEMENTS})"
        )));
    }
    if elem_min_bytes == 0 {
        if count > MAX_ZERO_WIDTH_ELEMENTS {
            return Err(ReadErr::Malformed(format!(
                "ClickHouse zero-width {kind} element count {count} exceeds maximum ({MAX_ZERO_WIDTH_ELEMENTS})"
            )));
        }
        return Ok(());
    }
    let min_needed = count
        .checked_mul(elem_min_bytes)
        .ok_or_else(|| ReadErr::Malformed(format!("ClickHouse {kind} size overflow")))?;
    if min_needed > remaining_bytes {
        return Err(ReadErr::NeedMore);
    }
    Ok(())
}

fn parse_header(
    buf: &[u8],
) -> std::result::Result<(Arc<ResultSchema>, Vec<ChType>, usize), ReadErr> {
    let mut pos = 0usize;
    let num_cols = read_len(buf, &mut pos)?;
    if num_cols > MAX_COLUMNS {
        return Err(ReadErr::Malformed(format!(
            "ClickHouse header column count {num_cols} exceeds maximum ({MAX_COLUMNS})"
        )));
    }

    let initial_cap = num_cols
        .min(buf.len().saturating_sub(pos) / 2)
        .min(MAX_INITIAL_CAPACITY);
    let mut names = Vec::with_capacity(initial_cap);
    for _ in 0..num_cols {
        names.push(read_str(buf, &mut pos)?.to_string());
    }

    let mut col_infos = Vec::with_capacity(names.len());
    let mut col_types = Vec::with_capacity(names.len());
    for name in names {
        let type_str = read_str(buf, &mut pos)?;
        let ch_type =
            parse_ch_type(type_str).map_err(|error| ReadErr::Malformed(error.to_string()))?;
        col_infos.push(ColumnInfo::with_type(
            name,
            ch_type.data_type(),
            type_str,
            Some(ch_type.is_nullable()),
        ));
        col_types.push(ch_type);
    }

    Ok((ResultSchema::new(col_infos), col_types, pos))
}

fn charge_chunk_elements(
    remaining_elements: &mut usize,
    count: usize,
    kind: &str,
) -> std::result::Result<(), ReadErr> {
    if let Some(next) = remaining_elements.checked_sub(count) {
        *remaining_elements = next;
        Ok(())
    } else {
        Err(ReadErr::ChunkBudgetExceeded(format!(
            "ClickHouse {kind} cumulative element count exceeds chunk budget ({MAX_CHUNK_ELEMENTS})"
        )))
    }
}

const fn signed_decimal_len(value: i32) -> usize {
    let neg = if value < 0 { 1 } else { 0 };
    let mut mag = value.unsigned_abs();
    let mut digits = 1usize;
    while mag >= 10 {
        mag /= 10;
        digits += 1;
    }
    neg + digits
}

fn enum8_decoded_len(entries: &[(i8, String)], raw: i8) -> usize {
    entries.iter().find(|(v, _)| *v == raw).map_or_else(
        || signed_decimal_len(i32::from(raw)),
        |(_, label)| label.len(),
    )
}

fn enum16_decoded_len(entries: &[(i16, String)], raw: i16) -> usize {
    entries.iter().find(|(v, _)| *v == raw).map_or_else(
        || signed_decimal_len(i32::from(raw)),
        |(_, label)| label.len(),
    )
}

fn charge_decoded_bytes(
    remaining_bytes: &mut usize,
    bytes: usize,
    kind: &str,
) -> std::result::Result<(), ReadErr> {
    if let Some(next) = remaining_bytes.checked_sub(bytes) {
        *remaining_bytes = next;
        Ok(())
    } else {
        Err(ReadErr::Malformed(format!(
            "ClickHouse {kind} decoded row size exceeds maximum chunk byte budget ({MAX_CHUNK_BYTES} bytes)"
        )))
    }
}

fn skip_row(
    buf: &[u8],
    pos: &mut usize,
    col_types: &[ChType],
    remaining_elements: &mut usize,
    remaining_bytes: &mut usize,
) -> std::result::Result<(), ReadErr> {
    charge_chunk_elements(remaining_elements, col_types.len(), "row")?;
    for ch_type in col_types {
        skip_value(buf, pos, ch_type, remaining_elements, remaining_bytes)?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "skips every ClickHouse RowBinary wire type while maintaining element- and decoded-byte-budget parity"
)]
fn skip_value(
    buf: &[u8],
    pos: &mut usize,
    ch_type: &ChType,
    remaining_elements: &mut usize,
    remaining_bytes: &mut usize,
) -> std::result::Result<(), ReadErr> {
    match ch_type {
        ChType::Nothing | ChType::Bool | ChType::Int8 | ChType::UInt8 => {
            let _ = read_bytes(buf, pos, 1)?;
            charge_decoded_bytes(remaining_bytes, 1, "scalar")?;
        }
        ChType::Enum8(entries) => {
            let raw = i8::from_le_bytes(read_exact::<1>(buf, pos)?);
            let decoded_len = enum8_decoded_len(entries, raw);
            charge_decoded_bytes(remaining_bytes, decoded_len, "Enum8")?;
        }
        ChType::Int16 | ChType::UInt16 => {
            let _ = read_bytes(buf, pos, 2)?;
            charge_decoded_bytes(remaining_bytes, 2, "scalar")?;
        }
        ChType::Date => {
            let _ = read_bytes(buf, pos, 2)?;
            charge_decoded_bytes(remaining_bytes, size_of::<Date>().max(4), "Date")?;
        }
        ChType::Enum16(entries) => {
            let raw = i16::from_le_bytes(read_exact::<2>(buf, pos)?);
            let decoded_len = enum16_decoded_len(entries, raw);
            charge_decoded_bytes(remaining_bytes, decoded_len, "Enum16")?;
        }
        ChType::Int32 | ChType::UInt32 | ChType::Float32 => {
            let _ = read_bytes(buf, pos, 4)?;
            charge_decoded_bytes(remaining_bytes, 4, "scalar")?;
        }
        ChType::Date32 => {
            let _ = read_bytes(buf, pos, 4)?;
            charge_decoded_bytes(remaining_bytes, size_of::<Date>().max(4), "Date32")?;
        }
        ChType::DateTime => {
            let _ = read_bytes(buf, pos, 4)?;
            charge_decoded_bytes(remaining_bytes, size_of::<DateTime>().max(8), "DateTime")?;
        }
        ChType::DateTimeTz => {
            let _ = read_bytes(buf, pos, 4)?;
            charge_decoded_bytes(
                remaining_bytes,
                size_of::<Timestamp>().max(16),
                "DateTimeTz",
            )?;
        }
        ChType::Decimal32(_) => {
            let _ = read_bytes(buf, pos, 4)?;
            charge_decoded_bytes(remaining_bytes, size_of::<Decimal>(), "Decimal32")?;
        }
        ChType::Ipv4 => {
            let _ = read_bytes(buf, pos, 4)?;
            charge_decoded_bytes(remaining_bytes, 16, "IPv4")?;
        }
        ChType::Int64 | ChType::UInt64 | ChType::Float64 => {
            let _ = read_bytes(buf, pos, 8)?;
            charge_decoded_bytes(remaining_bytes, 8, "scalar")?;
        }
        ChType::DateTime64(_) => {
            let _ = read_bytes(buf, pos, 8)?;
            charge_decoded_bytes(remaining_bytes, size_of::<DateTime>().max(8), "DateTime64")?;
        }
        ChType::DateTime64Tz(_) => {
            let _ = read_bytes(buf, pos, 8)?;
            charge_decoded_bytes(
                remaining_bytes,
                size_of::<Timestamp>().max(16),
                "DateTime64Tz",
            )?;
        }
        ChType::Decimal64(_) => {
            let _ = read_bytes(buf, pos, 8)?;
            charge_decoded_bytes(remaining_bytes, size_of::<Decimal>(), "Decimal64")?;
        }
        ChType::Int128 | ChType::UInt128 | ChType::Uuid => {
            let _ = read_bytes(buf, pos, 16)?;
            charge_decoded_bytes(remaining_bytes, 16, "scalar")?;
        }
        ChType::Decimal128(scale) => {
            let _ = read_bytes(buf, pos, 16)?;
            let decoded_len = if *scale <= 28 {
                size_of::<Decimal>()
            } else {
                48
            };
            charge_decoded_bytes(remaining_bytes, decoded_len, "Decimal128")?;
        }
        ChType::Ipv6 => {
            let _ = read_bytes(buf, pos, 16)?;
            charge_decoded_bytes(remaining_bytes, 40, "IPv6")?;
        }
        ChType::Decimal256(_) => {
            let _ = read_bytes(buf, pos, 32)?;
            charge_decoded_bytes(remaining_bytes, 80, "Decimal256")?;
        }
        ChType::String => {
            let len = read_len(buf, pos)?;
            charge_decoded_bytes(remaining_bytes, len, "String")?;
            let _ = read_bytes(buf, pos, len)?;
        }
        ChType::FixedString(len) => {
            charge_decoded_bytes(remaining_bytes, *len, "FixedString")?;
            let _ = read_bytes(buf, pos, *len)?;
        }
        ChType::Nullable(inner) => {
            let flag = *buf.get(*pos).ok_or(ReadErr::NeedMore)?;
            *pos += 1;
            match flag {
                0 => skip_value(buf, pos, inner, remaining_elements, remaining_bytes)?,
                1 => charge_decoded_bytes(remaining_bytes, 1, "Nullable")?,
                other => {
                    return Err(ReadErr::Malformed(format!(
                        "invalid ClickHouse Nullable marker byte: {other}"
                    )));
                }
            }
        }
        ChType::Array(inner) => {
            let count = read_len(buf, pos)?;
            let elem_min = inner.min_wire_bytes();
            validate_container_count(count, elem_min, buf.len().saturating_sub(*pos), "Array")?;
            charge_chunk_elements(remaining_elements, count, "Array")?;
            charge_decoded_bytes(
                remaining_bytes,
                count.saturating_mul(size_of::<Value>()),
                "Array",
            )?;
            if elem_min > 0 {
                for _ in 0..count {
                    skip_value(buf, pos, inner, remaining_elements, remaining_bytes)?;
                }
            } else {
                let nested_cost = inner.zero_width_element_cost();
                if nested_cost > 0 {
                    let total_nested = count.saturating_mul(nested_cost);
                    charge_chunk_elements(remaining_elements, total_nested, "Array")?;
                    charge_decoded_bytes(
                        remaining_bytes,
                        total_nested.saturating_mul(size_of::<Value>()),
                        "Array",
                    )?;
                }
            }
        }
        ChType::Tuple(elements) => {
            charge_chunk_elements(remaining_elements, elements.len(), "Tuple")?;
            charge_decoded_bytes(
                remaining_bytes,
                elements.len().saturating_mul(size_of::<Value>()),
                "Tuple",
            )?;
            for elem in elements {
                skip_value(buf, pos, elem, remaining_elements, remaining_bytes)?;
            }
        }
        ChType::Map(key_type, val_type) => {
            let count = read_len(buf, pos)?;
            let elem_min = key_type
                .min_wire_bytes()
                .saturating_add(val_type.min_wire_bytes());
            validate_container_count(count, elem_min, buf.len().saturating_sub(*pos), "Map")?;
            let kv_elements = count.saturating_mul(2);
            charge_chunk_elements(remaining_elements, kv_elements, "Map")?;
            charge_decoded_bytes(
                remaining_bytes,
                kv_elements.saturating_mul(size_of::<Value>()),
                "Map",
            )?;
            if elem_min > 0 {
                for _ in 0..count {
                    skip_value(buf, pos, key_type, remaining_elements, remaining_bytes)?;
                    skip_value(buf, pos, val_type, remaining_elements, remaining_bytes)?;
                }
            } else {
                let nested_cost = key_type
                    .zero_width_element_cost()
                    .saturating_add(val_type.zero_width_element_cost());
                if nested_cost > 0 {
                    let total_nested = count.saturating_mul(nested_cost);
                    charge_chunk_elements(remaining_elements, total_nested, "Map")?;
                    charge_decoded_bytes(
                        remaining_bytes,
                        total_nested.saturating_mul(size_of::<Value>()),
                        "Map",
                    )?;
                }
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "decodes every ClickHouse RowBinary type directly into a ColumnBuffer without intermediate allocations"
)]
fn decode_into_column(
    buf: &[u8],
    pos: &mut usize,
    ch_type: &ChType,
    col: &mut ColumnBuffer,
    remaining_elements: &mut usize,
) -> Result<()> {
    let map_err = |err: ReadErr| match err {
        ReadErr::NeedMore => {
            Error::decode("unexpected EOF while decoding ClickHouse row".to_string())
        }
        ReadErr::ChunkBudgetExceeded(msg) | ReadErr::Malformed(msg) => Error::decode(msg),
    };

    match ch_type {
        ChType::Nullable(inner) => {
            let flag = *buf
                .get(*pos)
                .ok_or_else(|| Error::decode("unexpected EOF in Nullable".to_string()))?;
            *pos += 1;
            if flag == 1 {
                col.push_null();
                return Ok(());
            }
            if flag != 0 {
                return Err(Error::decode(format!(
                    "invalid ClickHouse Nullable marker byte: {flag}"
                )));
            }
            decode_into_column(buf, pos, inner, col, remaining_elements)
        }
        ChType::Nothing => {
            let _ = read_bytes(buf, pos, 1).map_err(map_err)?;
            col.push_null();
            Ok(())
        }
        ChType::Bool => {
            let [b] = read_exact::<1>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::Bool(b != 0));
            Ok(())
        }
        ChType::Int8 => {
            let bytes = read_exact::<1>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::I8(i8::from_le_bytes(bytes)));
            Ok(())
        }
        ChType::Int16 => {
            let bytes = read_exact::<2>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::I16(i16::from_le_bytes(bytes)));
            Ok(())
        }
        ChType::Int32 => {
            let bytes = read_exact::<4>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::I32(i32::from_le_bytes(bytes)));
            Ok(())
        }
        ChType::Int64 => {
            let bytes = read_exact::<8>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::I64(i64::from_le_bytes(bytes)));
            Ok(())
        }
        ChType::Int128 => {
            let bytes = read_exact::<16>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::I128(i128::from_le_bytes(bytes)));
            Ok(())
        }
        ChType::UInt8 => {
            let [b] = read_exact::<1>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::U8(b));
            Ok(())
        }
        ChType::UInt16 => {
            let bytes = read_exact::<2>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::U16(u16::from_le_bytes(bytes)));
            Ok(())
        }
        ChType::UInt32 => {
            let bytes = read_exact::<4>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::U32(u32::from_le_bytes(bytes)));
            Ok(())
        }
        ChType::UInt64 => {
            let bytes = read_exact::<8>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::U64(u64::from_le_bytes(bytes)));
            Ok(())
        }
        ChType::UInt128 => {
            let bytes = read_exact::<16>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::U128(u128::from_le_bytes(bytes)));
            Ok(())
        }
        ChType::Float32 => {
            let bytes = read_exact::<4>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::F32(f32::from_le_bytes(bytes)));
            Ok(())
        }
        ChType::Float64 => {
            let bytes = read_exact::<8>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::F64(f64::from_le_bytes(bytes)));
            Ok(())
        }
        ChType::String => {
            let len = read_len(buf, pos).map_err(map_err)?;
            let slice = read_bytes(buf, pos, len).map_err(map_err)?;
            match std::str::from_utf8(slice) {
                Ok(s) => col.push_value_ref(ValueRef::Str(s)),
                Err(_) => col.push_value_ref(ValueRef::Bytes(slice)),
            }
            Ok(())
        }
        ChType::FixedString(len) => {
            let slice = read_bytes(buf, pos, *len).map_err(map_err)?;
            match std::str::from_utf8(slice) {
                Ok(s) => col.push_value_ref(ValueRef::Str(s)),
                Err(_) => col.push_value_ref(ValueRef::Bytes(slice)),
            }
            Ok(())
        }
        ChType::Date => {
            let bytes = read_exact::<2>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::Date(clickhouse_days_to_date(i64::from(
                u16::from_le_bytes(bytes),
            ))?));
            Ok(())
        }
        ChType::Date32 => {
            let bytes = read_exact::<4>(buf, pos).map_err(map_err)?;
            col.push_value_ref(ValueRef::Date(clickhouse_days_to_date(i64::from(
                i32::from_le_bytes(bytes),
            ))?));
            Ok(())
        }
        ChType::DateTime => {
            let bytes = read_exact::<4>(buf, pos).map_err(map_err)?;
            let secs = i64::from(u32::from_le_bytes(bytes));
            let dt = unix_secs_nanos_to_datetime(secs, 0)?;
            col.push_value_ref(ValueRef::DateTime(dt));
            Ok(())
        }
        ChType::DateTimeTz => {
            let bytes = read_exact::<4>(buf, pos).map_err(map_err)?;
            let secs = i64::from(u32::from_le_bytes(bytes));
            let ts = unix_secs_nanos_to_timestamp(secs, 0)?;
            col.push_value_ref(ValueRef::Timestamp(ts));
            Ok(())
        }
        ChType::DateTime64(precision) => {
            let bytes = read_exact::<8>(buf, pos).map_err(map_err)?;
            let ticks = i64::from_le_bytes(bytes);
            let dt = datetime64_to_datetime(ticks, *precision)?;
            col.push_value_ref(ValueRef::DateTime(dt));
            Ok(())
        }
        ChType::DateTime64Tz(precision) => {
            let bytes = read_exact::<8>(buf, pos).map_err(map_err)?;
            let ticks = i64::from_le_bytes(bytes);
            let ts = datetime64_to_timestamp(ticks, *precision)?;
            col.push_value_ref(ValueRef::Timestamp(ts));
            Ok(())
        }
        ChType::Uuid => {
            let hi = u64::from_le_bytes(read_exact::<8>(buf, pos).map_err(map_err)?);
            let lo = u64::from_le_bytes(read_exact::<8>(buf, pos).map_err(map_err)?);
            col.push_value_ref(ValueRef::Uuid(Uuid::from_u64_pair(hi, lo)));
            Ok(())
        }
        ChType::Decimal32(scale) => {
            let raw = i32::from_le_bytes(read_exact::<4>(buf, pos).map_err(map_err)?);
            push_decimal(col, i128::from(raw), *scale);
            Ok(())
        }
        ChType::Decimal64(scale) => {
            let raw = i64::from_le_bytes(read_exact::<8>(buf, pos).map_err(map_err)?);
            push_decimal(col, i128::from(raw), *scale);
            Ok(())
        }
        ChType::Decimal128(scale) => {
            let raw = i128::from_le_bytes(read_exact::<16>(buf, pos).map_err(map_err)?);
            push_decimal(col, raw, *scale);
            Ok(())
        }
        ChType::Decimal256(scale) => {
            let bytes = read_exact::<32>(buf, pos).map_err(map_err)?;
            let formatted = format_decimal256(&bytes, *scale);
            col.push_value_ref(ValueRef::Str(&formatted));
            Ok(())
        }
        ChType::Enum8(entries) => {
            let raw = i8::from_le_bytes(read_exact::<1>(buf, pos).map_err(map_err)?);
            if let Some((_, label)) = entries.iter().find(|(v, _)| *v == raw) {
                col.push_value_ref(ValueRef::Str(label.as_str()));
            } else {
                let fallback = raw.to_string();
                col.push_value_ref(ValueRef::Str(&fallback));
            }
            Ok(())
        }
        ChType::Enum16(entries) => {
            let raw = i16::from_le_bytes(read_exact::<2>(buf, pos).map_err(map_err)?);
            if let Some((_, label)) = entries.iter().find(|(v, _)| *v == raw) {
                col.push_value_ref(ValueRef::Str(label.as_str()));
            } else {
                let fallback = raw.to_string();
                col.push_value_ref(ValueRef::Str(&fallback));
            }
            Ok(())
        }
        ChType::Ipv4 => {
            let addr = Ipv4Addr::from(u32::from_le_bytes(
                read_exact::<4>(buf, pos).map_err(map_err)?,
            ));
            let s = addr.to_string();
            col.push_value_ref(ValueRef::Str(&s));
            Ok(())
        }
        ChType::Ipv6 => {
            let addr = Ipv6Addr::from(read_exact::<16>(buf, pos).map_err(map_err)?);
            let s = addr.to_string();
            col.push_value_ref(ValueRef::Str(&s));
            Ok(())
        }
        ChType::Array(inner) => {
            let count = read_len(buf, pos).map_err(map_err)?;
            validate_container_count(
                count,
                inner.min_wire_bytes(),
                buf.len().saturating_sub(*pos),
                "Array",
            )
            .map_err(map_err)?;
            charge_chunk_elements(remaining_elements, count, "Array").map_err(map_err)?;
            let mut items = Vec::with_capacity(count.min(MAX_INITIAL_CAPACITY));
            for _ in 0..count {
                items.push(decode_owned_value(buf, pos, inner, remaining_elements)?);
            }
            col.push_value(Value::Array(items));
            Ok(())
        }
        ChType::Tuple(elements) => {
            charge_chunk_elements(remaining_elements, elements.len(), "Tuple").map_err(map_err)?;
            let mut items = Vec::with_capacity(elements.len());
            for elem in elements {
                items.push(decode_owned_value(buf, pos, elem, remaining_elements)?);
            }
            col.push_value(Value::Array(items));
            Ok(())
        }
        ChType::Map(key_type, val_type) => {
            let count = read_len(buf, pos).map_err(map_err)?;
            let elem_min = key_type
                .min_wire_bytes()
                .saturating_add(val_type.min_wire_bytes());
            validate_container_count(count, elem_min, buf.len().saturating_sub(*pos), "Map")
                .map_err(map_err)?;
            charge_chunk_elements(remaining_elements, count.saturating_mul(2), "Map")
                .map_err(map_err)?;
            let mut map = IndexMap::with_capacity(count.min(MAX_INITIAL_CAPACITY));
            for _ in 0..count {
                let key = decode_owned_value(buf, pos, key_type, remaining_elements)?;
                let val = decode_owned_value(buf, pos, val_type, remaining_elements)?;
                map.insert(key, val);
            }
            col.push_value(Value::map(map));
            Ok(())
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "decodes nested ClickHouse Array/Tuple/Map elements into owned Values"
)]
fn decode_owned_value(
    buf: &[u8],
    pos: &mut usize,
    ch_type: &ChType,
    remaining_elements: &mut usize,
) -> Result<Value> {
    let map_err = |err: ReadErr| match err {
        ReadErr::NeedMore => {
            Error::decode("unexpected EOF while decoding nested value".to_string())
        }
        ReadErr::ChunkBudgetExceeded(msg) | ReadErr::Malformed(msg) => Error::decode(msg),
    };

    match ch_type {
        ChType::Nullable(inner) => {
            let flag = *buf
                .get(*pos)
                .ok_or_else(|| Error::decode("unexpected EOF in Nullable".to_string()))?;
            *pos += 1;
            if flag == 1 {
                Ok(Value::Null)
            } else if flag == 0 {
                decode_owned_value(buf, pos, inner, remaining_elements)
            } else {
                Err(Error::decode(format!(
                    "invalid ClickHouse Nullable marker byte: {flag}"
                )))
            }
        }
        ChType::Nothing => {
            let _ = read_bytes(buf, pos, 1).map_err(map_err)?;
            Ok(Value::Null)
        }
        ChType::Bool => Ok(Value::Bool(
            read_exact::<1>(buf, pos).map_err(map_err)?[0] != 0,
        )),
        ChType::Int8 => Ok(Value::I8(i8::from_le_bytes(
            read_exact::<1>(buf, pos).map_err(map_err)?,
        ))),
        ChType::Int16 => Ok(Value::I16(i16::from_le_bytes(
            read_exact::<2>(buf, pos).map_err(map_err)?,
        ))),
        ChType::Int32 => Ok(Value::I32(i32::from_le_bytes(
            read_exact::<4>(buf, pos).map_err(map_err)?,
        ))),
        ChType::Int64 => Ok(Value::I64(i64::from_le_bytes(
            read_exact::<8>(buf, pos).map_err(map_err)?,
        ))),
        ChType::Int128 => Ok(Value::I128(i128::from_le_bytes(
            read_exact::<16>(buf, pos).map_err(map_err)?,
        ))),
        ChType::UInt8 => Ok(Value::U8(read_exact::<1>(buf, pos).map_err(map_err)?[0])),
        ChType::UInt16 => Ok(Value::U16(u16::from_le_bytes(
            read_exact::<2>(buf, pos).map_err(map_err)?,
        ))),
        ChType::UInt32 => Ok(Value::U32(u32::from_le_bytes(
            read_exact::<4>(buf, pos).map_err(map_err)?,
        ))),
        ChType::UInt64 => Ok(Value::U64(u64::from_le_bytes(
            read_exact::<8>(buf, pos).map_err(map_err)?,
        ))),
        ChType::UInt128 => Ok(Value::U128(u128::from_le_bytes(
            read_exact::<16>(buf, pos).map_err(map_err)?,
        ))),
        ChType::Float32 => Ok(Value::F32(f32::from_le_bytes(
            read_exact::<4>(buf, pos).map_err(map_err)?,
        ))),
        ChType::Float64 => Ok(Value::F64(f64::from_le_bytes(
            read_exact::<8>(buf, pos).map_err(map_err)?,
        ))),
        ChType::String => {
            let len = read_len(buf, pos).map_err(map_err)?;
            let slice = read_bytes(buf, pos, len).map_err(map_err)?;
            Ok(match std::str::from_utf8(slice) {
                Ok(s) => Value::String(s.to_string()),
                Err(_) => Value::Bytes(slice.to_vec()),
            })
        }
        ChType::FixedString(len) => {
            let slice = read_bytes(buf, pos, *len).map_err(map_err)?;
            Ok(match std::str::from_utf8(slice) {
                Ok(s) => Value::String(s.to_string()),
                Err(_) => Value::Bytes(slice.to_vec()),
            })
        }
        ChType::Date => {
            let days = i64::from(u16::from_le_bytes(
                read_exact::<2>(buf, pos).map_err(map_err)?,
            ));
            Ok(Value::Date(clickhouse_days_to_date(days)?))
        }
        ChType::Date32 => {
            let days = i64::from(i32::from_le_bytes(
                read_exact::<4>(buf, pos).map_err(map_err)?,
            ));
            Ok(Value::Date(clickhouse_days_to_date(days)?))
        }
        ChType::DateTime => {
            let secs = i64::from(u32::from_le_bytes(
                read_exact::<4>(buf, pos).map_err(map_err)?,
            ));
            Ok(Value::DateTime(unix_secs_nanos_to_datetime(secs, 0)?))
        }
        ChType::DateTimeTz => {
            let secs = i64::from(u32::from_le_bytes(
                read_exact::<4>(buf, pos).map_err(map_err)?,
            ));
            Ok(Value::Timestamp(unix_secs_nanos_to_timestamp(secs, 0)?))
        }
        ChType::DateTime64(precision) => {
            let ticks = i64::from_le_bytes(read_exact::<8>(buf, pos).map_err(map_err)?);
            Ok(Value::DateTime(datetime64_to_datetime(ticks, *precision)?))
        }
        ChType::DateTime64Tz(precision) => {
            let ticks = i64::from_le_bytes(read_exact::<8>(buf, pos).map_err(map_err)?);
            Ok(Value::Timestamp(datetime64_to_timestamp(
                ticks, *precision,
            )?))
        }
        ChType::Uuid => {
            let hi = u64::from_le_bytes(read_exact::<8>(buf, pos).map_err(map_err)?);
            let lo = u64::from_le_bytes(read_exact::<8>(buf, pos).map_err(map_err)?);
            Ok(Value::Uuid(Uuid::from_u64_pair(hi, lo)))
        }
        ChType::Decimal32(scale) => {
            let raw = i32::from_le_bytes(read_exact::<4>(buf, pos).map_err(map_err)?);
            Ok(decimal_value(i128::from(raw), *scale))
        }
        ChType::Decimal64(scale) => {
            let raw = i64::from_le_bytes(read_exact::<8>(buf, pos).map_err(map_err)?);
            Ok(decimal_value(i128::from(raw), *scale))
        }
        ChType::Decimal128(scale) => {
            let raw = i128::from_le_bytes(read_exact::<16>(buf, pos).map_err(map_err)?);
            Ok(decimal_value(raw, *scale))
        }
        ChType::Decimal256(scale) => {
            let bytes = read_exact::<32>(buf, pos).map_err(map_err)?;
            Ok(Value::String(format_decimal256(&bytes, *scale)))
        }
        ChType::Enum8(entries) => {
            let raw = i8::from_le_bytes(read_exact::<1>(buf, pos).map_err(map_err)?);
            Ok(Value::String(
                entries
                    .iter()
                    .find(|(v, _)| *v == raw)
                    .map_or_else(|| raw.to_string(), |(_, label)| label.clone()),
            ))
        }
        ChType::Enum16(entries) => {
            let raw = i16::from_le_bytes(read_exact::<2>(buf, pos).map_err(map_err)?);
            Ok(Value::String(
                entries
                    .iter()
                    .find(|(v, _)| *v == raw)
                    .map_or_else(|| raw.to_string(), |(_, label)| label.clone()),
            ))
        }
        ChType::Ipv4 => {
            let addr = Ipv4Addr::from(u32::from_le_bytes(
                read_exact::<4>(buf, pos).map_err(map_err)?,
            ));
            Ok(Value::String(addr.to_string()))
        }
        ChType::Ipv6 => {
            let addr = Ipv6Addr::from(read_exact::<16>(buf, pos).map_err(map_err)?);
            Ok(Value::String(addr.to_string()))
        }
        ChType::Array(inner) => {
            let count = read_len(buf, pos).map_err(map_err)?;
            validate_container_count(
                count,
                inner.min_wire_bytes(),
                buf.len().saturating_sub(*pos),
                "Array",
            )
            .map_err(map_err)?;
            charge_chunk_elements(remaining_elements, count, "Array").map_err(map_err)?;
            let mut items = Vec::with_capacity(count.min(MAX_INITIAL_CAPACITY));
            for _ in 0..count {
                items.push(decode_owned_value(buf, pos, inner, remaining_elements)?);
            }
            Ok(Value::Array(items))
        }
        ChType::Tuple(elements) => {
            charge_chunk_elements(remaining_elements, elements.len(), "Tuple").map_err(map_err)?;
            let mut items = Vec::with_capacity(elements.len());
            for elem in elements {
                items.push(decode_owned_value(buf, pos, elem, remaining_elements)?);
            }
            Ok(Value::Array(items))
        }
        ChType::Map(key_type, val_type) => {
            let count = read_len(buf, pos).map_err(map_err)?;
            let elem_min = key_type
                .min_wire_bytes()
                .saturating_add(val_type.min_wire_bytes());
            validate_container_count(count, elem_min, buf.len().saturating_sub(*pos), "Map")
                .map_err(map_err)?;
            charge_chunk_elements(remaining_elements, count.saturating_mul(2), "Map")
                .map_err(map_err)?;
            let mut map = IndexMap::with_capacity(count.min(MAX_INITIAL_CAPACITY));
            for _ in 0..count {
                let key = decode_owned_value(buf, pos, key_type, remaining_elements)?;
                let val = decode_owned_value(buf, pos, val_type, remaining_elements)?;
                map.insert(key, val);
            }
            Ok(Value::map(map))
        }
    }
}

fn push_decimal(col: &mut ColumnBuffer, raw: i128, scale: u32) {
    if scale <= 28
        && let Ok(dec) = Decimal::try_from_i128_with_scale(raw, scale)
    {
        col.push_value_ref(ValueRef::Decimal(dec));
    } else {
        let formatted = format_i128_decimal(raw, scale);
        col.push_value_ref(ValueRef::Str(&formatted));
    }
}

fn decimal_value(raw: i128, scale: u32) -> Value {
    if scale <= 28
        && let Ok(dec) = Decimal::try_from_i128_with_scale(raw, scale)
    {
        Value::Decimal(dec)
    } else {
        Value::String(format_i128_decimal(raw, scale))
    }
}

fn format_i128_decimal(raw: i128, scale: u32) -> String {
    let negative = raw < 0;
    let abs_digits = raw.unsigned_abs().to_string();
    format_scaled_digits(negative, &abs_digits, scale as usize)
}

fn format_decimal256(bytes: &[u8; 32], scale: u32) -> String {
    // 256-bit signed two's complement little-endian integer.
    let negative = (bytes[31] & 0x80) != 0;
    let mut mag = *bytes;
    if negative {
        let mut carry = 1u16;
        for byte in &mut mag {
            let inverted = u16::from(!*byte) + carry;
            #[expect(
                clippy::cast_possible_truncation,
                reason = "low 8 bits of byte-wise two's complement negation"
            )]
            let low_byte = inverted as u8;
            *byte = low_byte;
            carry = inverted >> 8;
        }
    }

    // Convert little-endian 256-bit unsigned integer to base-10 digits.
    let mut limbs = [0u32; 8];
    for (slot, chunk) in limbs.iter_mut().zip(mag.as_chunks::<4>().0) {
        *slot = u32::from_le_bytes(*chunk);
    }
    let mut digits = Vec::new();
    while limbs.iter().any(|&limb| limb != 0) {
        let mut rem = 0u64;
        for limb in limbs.iter_mut().rev() {
            let cur = (rem << 32) | u64::from(*limb);
            #[expect(
                clippy::cast_possible_truncation,
                reason = "quotient of 64-bit value with upper 32 bits < 10 divided by 10 fits in u32"
            )]
            let quotient = (cur / 10) as u32;
            *limb = quotient;
            rem = cur % 10;
        }
        #[expect(clippy::cast_possible_truncation, reason = "rem is always in 0..10")]
        digits.push(b'0' + (rem as u8));
    }
    if digits.is_empty() {
        digits.push(b'0');
    } else {
        digits.reverse();
    }
    let abs_digits = String::from_utf8(digits).unwrap_or_else(|_| "0".to_string());
    format_scaled_digits(negative, &abs_digits, scale as usize)
}

fn format_scaled_digits(negative: bool, digits: &str, scale: usize) -> String {
    let mut out = String::with_capacity(digits.len() + scale + 3);
    if negative {
        out.push('-');
    }
    if scale == 0 {
        out.push_str(digits);
    } else if digits.len() <= scale {
        out.push_str("0.");
        for _ in 0..(scale - digits.len()) {
            out.push('0');
        }
        out.push_str(digits);
    } else {
        let split = digits.len() - scale;
        let (integer, fraction) = digits.split_at(split);
        out.push_str(integer);
        out.push('.');
        out.push_str(fraction);
    }
    out
}

fn unix_secs_nanos_to_timestamp(secs: i64, nanos: i32) -> Result<Timestamp> {
    Timestamp::new(secs, nanos).map_err(|error| {
        Error::decode(format!(
            "invalid ClickHouse DateTime ({secs}.{nanos}): {error}"
        ))
    })
}

fn unix_secs_nanos_to_datetime(secs: i64, nanos: i32) -> Result<DateTime> {
    let ts = unix_secs_nanos_to_timestamp(secs, nanos)?;
    Ok(Offset::UTC.to_datetime(ts))
}

fn datetime64_to_timestamp(ticks: i64, precision: u32) -> Result<Timestamp> {
    let scale = 10i64.pow(precision);
    let secs = ticks.div_euclid(scale);
    let subsec = ticks.rem_euclid(scale);
    let nanos_multiplier = 10i64.pow(9 - precision);
    let nanos = i32::try_from(subsec * nanos_multiplier)?;
    unix_secs_nanos_to_timestamp(secs, nanos)
}

fn datetime64_to_datetime(ticks: i64, precision: u32) -> Result<DateTime> {
    let ts = datetime64_to_timestamp(ticks, precision)?;
    Ok(Offset::UTC.to_datetime(ts))
}

/// Incremental `RowBinaryWithNamesAndTypes` buffer state shared between the live HTTP stream and
/// unit tests.
#[derive(Debug)]
struct RowBinaryDecoder {
    schema: Arc<ResultSchema>,
    col_types: Vec<ChType>,
    buf: Vec<u8>,
    pos: usize,
    in_progress: Option<ColumnChunk>,
    in_progress_bytes: usize,
    remaining_chunk_elements: usize,
}

impl RowBinaryDecoder {
    const fn new(
        schema: Arc<ResultSchema>,
        col_types: Vec<ChType>,
        buf: Vec<u8>,
        pos: usize,
    ) -> Self {
        Self {
            schema,
            col_types,
            buf,
            pos,
            in_progress: None,
            in_progress_bytes: 0,
            remaining_chunk_elements: MAX_CHUNK_ELEMENTS,
        }
    }

    fn push_bytes(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty() {
            return Ok(());
        }
        if self.pos > 0 {
            self.compact();
        }
        if self.buf.len().saturating_add(bytes.len()) > MAX_ROW_BUFFER_BYTES {
            return Err(Error::decode(format!(
                "ClickHouse RowBinary row buffer exceeds maximum size ({MAX_ROW_BUFFER_BYTES} bytes)"
            )));
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    fn compact(&mut self) {
        if self.pos == 0 {
            return;
        }
        if self.pos >= self.buf.len() {
            self.buf.clear();
        } else {
            let remaining = self.buf.len() - self.pos;
            self.buf.copy_within(self.pos.., 0);
            self.buf.truncate(remaining);
        }
        self.pos = 0;
    }

    /// Clears buffered partial state after a terminal decode/stream error so subsequent polls
    /// cannot observe misaligned column buffers or re-parse corrupted bytes.
    fn reset_on_error(&mut self) {
        self.in_progress = None;
        self.in_progress_bytes = 0;
        self.buf.clear();
        self.pos = 0;
        self.remaining_chunk_elements = MAX_CHUNK_ELEMENTS;
    }

    /// Maximum rows allowed in a single [`ColumnChunk`] given the schema width, ensuring
    /// `max_chunk_rows * col_types.len() <= MAX_CHUNK_ELEMENTS` (with at least 1 row).
    fn max_chunk_rows(&self) -> usize {
        (MAX_CHUNK_ELEMENTS / self.col_types.len().max(1)).clamp(1, CHUNK_ROWS)
    }

    /// Initial row pre-allocation capacity for a new [`ColumnChunk`], bounded to avoid severe
    /// upfront memory amplification on wide schemas with very few rows.
    fn initial_chunk_capacity(&self) -> usize {
        let cols = self.col_types.len().max(1);
        self.max_chunk_rows()
            .min((MAX_INITIAL_CHUNK_CELLS / cols).max(1))
    }

    /// Decodes complete rows from `self.buf` into `self.in_progress` up to `self.max_chunk_rows()`,
    /// within the `MAX_CHUNK_ELEMENTS` cell budget, and within the `MAX_CHUNK_BYTES` byte budget.
    /// Returns `Ok(Some(chunk))` once a bounded chunk is ready, or `Ok(None)` when more input
    /// bytes are needed.
    fn decode_step(&mut self) -> Result<Option<ColumnChunk>> {
        if self.col_types.is_empty() {
            return Ok(None);
        }

        let max_chunk_rows = self.max_chunk_rows();
        let initial_chunk_cap = self.initial_chunk_capacity();

        while self.pos < self.buf.len() {
            let mut probe = self.pos;
            let mut probe_budget = self.remaining_chunk_elements;
            let mut probe_bytes = MAX_CHUNK_BYTES;
            match skip_row(
                &self.buf,
                &mut probe,
                &self.col_types,
                &mut probe_budget,
                &mut probe_bytes,
            ) {
                Ok(()) => {}
                Err(ReadErr::NeedMore) => break,
                Err(ReadErr::ChunkBudgetExceeded(msg)) => {
                    if self.in_progress.as_ref().is_some_and(|c| c.row_count() > 0) {
                        // Flush already-decoded rows and reset the chunk budgets so multi-row
                        // queries spanning > MAX_CHUNK_ELEMENTS across < max_chunk_rows stream cleanly.
                        self.in_progress_bytes = 0;
                        self.remaining_chunk_elements = MAX_CHUNK_ELEMENTS;
                        return Ok(self.in_progress.take());
                    }
                    // A single row alone exceeds MAX_CHUNK_ELEMENTS: fail closed against OOM bombs.
                    return Err(Error::decode(msg));
                }
                Err(ReadErr::Malformed(msg)) => return Err(Error::decode(msg)),
            }
            if probe == self.pos {
                return Err(Error::decode(
                    "ClickHouse RowBinary row decoded zero bytes (zero-width schema)",
                ));
            }
            let row_wire_bytes = probe - self.pos;
            let row_decoded_bytes = MAX_CHUNK_BYTES.saturating_sub(probe_bytes);
            let row_bytes = row_wire_bytes.max(row_decoded_bytes);
            if self.in_progress.as_ref().is_some_and(|c| c.row_count() > 0)
                && self.in_progress_bytes.saturating_add(row_bytes) > MAX_CHUNK_BYTES
            {
                self.in_progress_bytes = 0;
                self.remaining_chunk_elements = MAX_CHUNK_ELEMENTS;
                return Ok(self.in_progress.take());
            }

            charge_chunk_elements(
                &mut self.remaining_chunk_elements,
                self.col_types.len(),
                "row",
            )
            .map_err(|err| match err {
                ReadErr::NeedMore => {
                    Error::decode("unexpected EOF while decoding ClickHouse row".to_string())
                }
                ReadErr::ChunkBudgetExceeded(msg) | ReadErr::Malformed(msg) => Error::decode(msg),
            })?;

            let chunk = self.in_progress.get_or_insert_with(|| {
                ColumnChunk::with_capacity(Arc::clone(&self.schema), initial_chunk_cap)
            });
            let mut cursor = self.pos;
            for (col_idx, ch_type) in self.col_types.iter().enumerate() {
                let col_buf = chunk.column_mut(col_idx).ok_or_else(|| {
                    Error::decode(format!("column index {col_idx} out of bounds"))
                })?;
                decode_into_column(
                    &self.buf,
                    &mut cursor,
                    ch_type,
                    col_buf,
                    &mut self.remaining_chunk_elements,
                )?;
            }
            if cursor == self.pos {
                return Err(Error::decode(
                    "ClickHouse RowBinary row decoded zero bytes (zero-width schema)",
                ));
            }
            let decoded_wire_bytes = cursor - self.pos;
            let decoded_row_bytes = decoded_wire_bytes.max(row_decoded_bytes);
            chunk.finish_row();
            self.pos = cursor;
            self.in_progress_bytes = self.in_progress_bytes.saturating_add(decoded_row_bytes);

            if self.pos >= COMPACT_THRESHOLD {
                self.compact();
            }

            if self.in_progress.as_ref().is_some_and(|c| {
                c.row_count() >= max_chunk_rows
                    || self.remaining_chunk_elements < self.col_types.len()
                    || self.in_progress_bytes >= MAX_CHUNK_BYTES
            }) {
                if self.pos == self.buf.len() {
                    self.buf.clear();
                    self.pos = 0;
                }
                self.in_progress_bytes = 0;
                self.remaining_chunk_elements = MAX_CHUNK_ELEMENTS;
                return Ok(self.in_progress.take());
            }
        }

        Ok(None)
    }

    /// Flushes any remaining rows at EOF, failing if truncated trailing bytes remain.
    fn finish_eof(&mut self) -> Result<Option<ColumnChunk>> {
        if let Some(full) = self.decode_step()? {
            return Ok(Some(full));
        }
        if self.pos < self.buf.len() {
            return Err(Error::decode(format!(
                "unexpected EOF in ClickHouse RowBinary stream with {} trailing bytes",
                self.buf.len() - self.pos
            )));
        }
        self.in_progress_bytes = 0;
        self.remaining_chunk_elements = MAX_CHUNK_ELEMENTS;
        Ok(self.in_progress.take().filter(|c| c.row_count() > 0))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CursorState {
    Unstarted,
    Row,
    Batch,
}

/// Streaming `ClickHouse` query result decoding `RowBinaryWithNamesAndTypes` incrementally into
/// bounded [`ColumnChunk`]s (at most 1024 rows, scaled down for wide schemas).
pub struct ClickHouseQueryResult {
    decoder: RowBinaryDecoder,
    cursor: BytesCursor,
    timeout: Duration,
    read_deadline: Option<Pin<Box<tokio::time::Sleep>>>,
    eof: bool,
    active: Option<ChunkCursor>,
    state: CursorState,
}

impl std::fmt::Debug for ClickHouseQueryResult {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClickHouseQueryResult")
            .field("schema", &self.decoder.schema)
            .field("eof", &self.eof)
            .finish_non_exhaustive()
    }
}

impl ClickHouseQueryResult {
    /// Reads only the `RowBinaryWithNamesAndTypes` header from `cursor` and returns a streaming
    /// [`ClickHouseQueryResult`] whose body will be decoded incrementally in bounded chunks.
    pub(crate) async fn from_cursor(mut cursor: BytesCursor, timeout: Duration) -> Result<Self> {
        let mut buf = Vec::new();
        let mut eof = false;

        let (schema, col_types, header_end) = loop {
            if !buf.is_empty() {
                let header_window = buf.get(..buf.len().min(MAX_HEADER_BYTES)).unwrap_or(&buf);
                match parse_header(header_window) {
                    Ok(parsed) => break parsed,
                    Err(ReadErr::NeedMore) => {
                        if buf.len() >= MAX_HEADER_BYTES {
                            return Err(Error::decode(format!(
                                "ClickHouse RowBinary header exceeds maximum size ({MAX_HEADER_BYTES} bytes)"
                            )));
                        }
                    }
                    Err(ReadErr::ChunkBudgetExceeded(msg) | ReadErr::Malformed(msg)) => {
                        return Err(Error::decode(msg));
                    }
                }
            }

            if eof {
                if buf.is_empty() {
                    break (ResultSchema::empty(), Vec::new(), 0);
                }
                return Err(Error::decode(
                    "unexpected EOF while reading ClickHouse RowBinary header".to_string(),
                ));
            }

            match cursor.next().await.map_err(Error::io_from)? {
                Some(chunk) => {
                    if buf.len().saturating_add(chunk.len()) > MAX_ROW_BUFFER_BYTES {
                        return Err(Error::decode(format!(
                            "ClickHouse RowBinary initial chunk exceeds maximum row buffer size ({MAX_ROW_BUFFER_BYTES} bytes)"
                        )));
                    }
                    buf.extend_from_slice(&chunk);
                }
                None => eof = true,
            }
        };

        let mut decoder = RowBinaryDecoder::new(schema, col_types, buf, header_end);
        decoder.compact();

        Ok(Self {
            decoder,
            cursor,
            timeout,
            read_deadline: None,
            eof,
            active: None,
            state: CursorState::Unstarted,
        })
    }

    fn poll_next_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<ColumnChunk>>> {
        loop {
            match self.decoder.decode_step() {
                Ok(Some(chunk)) => return Poll::Ready(Ok(Some(chunk))),
                Ok(None) => {}
                Err(err) => {
                    self.eof = true;
                    self.read_deadline = None;
                    self.decoder.reset_on_error();
                    return Poll::Ready(Err(err));
                }
            }

            if self.eof {
                self.read_deadline = None;
                let res = self.decoder.finish_eof();
                if res.is_err() {
                    self.decoder.reset_on_error();
                }
                return Poll::Ready(res);
            }

            match self.cursor.poll_next(cx) {
                Poll::Pending => {
                    let deadline = self
                        .read_deadline
                        .get_or_insert_with(|| Box::pin(tokio::time::sleep(self.timeout)));
                    if deadline.as_mut().poll(cx).is_ready() {
                        self.eof = true;
                        self.read_deadline = None;
                        self.decoder.reset_on_error();
                        return Poll::Ready(Err(Error::cancelled(
                            "ClickHouse query stream timed out",
                        )));
                    }
                    return Poll::Pending;
                }
                Poll::Ready(Err(error)) => {
                    self.eof = true;
                    self.read_deadline = None;
                    self.decoder.reset_on_error();
                    return Poll::Ready(Err(Error::io(error.to_string())));
                }
                Poll::Ready(Ok(None)) => {
                    self.eof = true;
                    self.read_deadline = None;
                }
                Poll::Ready(Ok(Some(bytes))) => {
                    self.read_deadline = None;
                    if let Err(err) = self.decoder.push_bytes(&bytes) {
                        self.eof = true;
                        self.decoder.reset_on_error();
                        return Poll::Ready(Err(err));
                    }
                }
            }
        }
    }
}

impl QueryResult for ClickHouseQueryResult {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.decoder.schema
    }

    fn poll_advance(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(cursor) = &mut this.active {
            if this.state == CursorState::Row {
                let next = cursor.row_index() + 1;
                if next < cursor.chunk().row_count() {
                    cursor.set_row(next);
                    return Poll::Ready(Ok(true));
                }
            }
            this.active = None;
            this.state = CursorState::Unstarted;
        }

        let Some(chunk) = std::task::ready!(this.poll_next_chunk(cx))? else {
            return Poll::Ready(Ok(false));
        };
        this.active = Some(ChunkCursor::new(chunk));
        this.state = CursorState::Row;
        Poll::Ready(Ok(true))
    }

    fn current_row(&self) -> Option<&dyn Row> {
        if self.state != CursorState::Row {
            return None;
        }
        self.active.as_ref().map(|cursor| cursor as &dyn Row)
    }

    fn poll_advance_batch(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<bool>> {
        let this = self.get_mut();
        if let Some(cursor) = &this.active
            && this.state == CursorState::Row
            && cursor.row_index() + 1 < cursor.chunk().row_count()
        {
            return Poll::Ready(Err(Error::decode(
                "cannot switch from row iteration to batch iteration mid-batch",
            )));
        }
        this.active = None;
        this.state = CursorState::Unstarted;

        let Some(chunk) = std::task::ready!(this.poll_next_chunk(cx))? else {
            return Poll::Ready(Ok(false));
        };
        this.active = Some(ChunkCursor::new(chunk));
        this.state = CursorState::Batch;
        Poll::Ready(Ok(true))
    }

    fn current_batch(&self) -> Option<&dyn ColumnBatch> {
        if self.state != CursorState::Batch {
            return None;
        }
        self.active
            .as_ref()
            .map(|cursor| cursor.chunk() as &dyn ColumnBatch)
    }
}

impl TypedQueryResult for ClickHouseQueryResult {
    type Row<'r>
        = ChunkCursor
    where
        Self: 'r;

    #[inline]
    fn current_typed_row(&self) -> Option<&ChunkCursor> {
        if self.state != CursorState::Row {
            return None;
        }
        self.active.as_ref()
    }
}

#[cfg(test)]
pub(crate) mod test_helpers {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    pub(crate) fn write_varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let mut byte = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if v == 0 {
                break;
            }
        }
    }

    pub(crate) fn write_str(out: &mut Vec<u8>, s: &str) {
        write_varint(out, s.len() as u64);
        out.extend_from_slice(s.as_bytes());
    }

    pub(crate) fn write_bytes_len_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
        write_varint(out, bytes.len() as u64);
        out.extend_from_slice(bytes);
    }

    pub(crate) fn write_nullable_str(out: &mut Vec<u8>, s: Option<&str>) {
        if let Some(val) = s {
            out.push(0);
            write_str(out, val);
        } else {
            out.push(1);
        }
    }

    pub(crate) fn write_header(out: &mut Vec<u8>, cols: &[(&str, &str)]) {
        write_varint(out, cols.len() as u64);
        for (name, _) in cols {
            write_str(out, name);
        }
        for (_, typ) in cols {
            write_str(out, typ);
        }
    }

    pub(crate) async fn read_http_request(socket: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 4096];
        let mut header_end = None;
        let mut content_length = 0usize;
        let mut is_chunked = false;

        loop {
            let n = socket.read(&mut tmp).await.expect("read http request");
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);

            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let end = pos + 4;
                header_end = Some(end);
                let headers = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
                for line in headers.lines() {
                    if let Some(val) = line.strip_prefix("content-length:") {
                        content_length = val.trim().parse().unwrap_or(0);
                    }
                    if line.contains("transfer-encoding:") && line.contains("chunked") {
                        is_chunked = true;
                    }
                }
            }

            if let Some(end) = header_end {
                if is_chunked {
                    if buf[end..].windows(5).any(|w| w == b"0\r\n\r\n") {
                        break;
                    }
                } else if buf.len() >= end + content_length {
                    break;
                }
            }
        }
        String::from_utf8_lossy(&buf).into_owned()
    }

    pub(crate) async fn write_http_response(socket: &mut TcpStream, status: &str, body: &[u8]) {
        let header = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        socket
            .write_all(header.as_bytes())
            .await
            .expect("write response header");
        if !body.is_empty() {
            socket.write_all(body).await.expect("write response body");
        }
        socket.shutdown().await.expect("shutdown socket");
    }
}

#[cfg(test)]
mod tests {
    use super::test_helpers::{
        read_http_request, write_bytes_len_prefixed, write_header, write_http_response, write_str,
        write_varint,
    };
    use super::*;
    use crate::Driver;
    use rsql_driver::{QueryResultExt, RowExt, TypedConnectionExt, TypedDriver};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn test_parse_column_type() {
        assert_eq!(parse_column_type("Array(Int8)"), (Some("Array"), "Int8"));
        assert_eq!(
            parse_column_type("Nullable(String)"),
            (Some("Nullable"), "String")
        );
        assert_eq!(parse_column_type("Int64"), (None, "Int64"));
        assert_eq!(
            parse_column_type("LowCardinality(Nullable(String))"),
            (Some("LowCardinality"), "Nullable(String)")
        );
    }

    #[test]
    fn test_parse_ch_type_variants() -> Result<()> {
        assert_eq!(parse_ch_type("LowCardinality(String)")?, ChType::String);
        assert_eq!(
            parse_ch_type("Nullable(Int32)")?,
            ChType::Nullable(Box::new(ChType::Int32))
        );
        assert_eq!(parse_ch_type("FixedString(8)")?, ChType::FixedString(8));
        assert_eq!(parse_ch_type("Decimal(10, 2)")?, ChType::Decimal64(2));
        assert_eq!(parse_ch_type("Decimal(5, 2)")?, ChType::Decimal32(2));
        assert_eq!(parse_ch_type("Decimal(30, 4)")?, ChType::Decimal128(4));
        assert_eq!(
            parse_ch_type("DateTime64(3, 'UTC')")?,
            ChType::DateTime64Tz(3)
        );
        assert_eq!(parse_ch_type("DateTime64(3)")?, ChType::DateTime64(3));
        assert_eq!(
            parse_ch_type("Map(String, Array(Int32))")?,
            ChType::Map(
                Box::new(ChType::String),
                Box::new(ChType::Array(Box::new(ChType::Int32)))
            )
        );
        Ok(())
    }

    fn build_all_types_wire(uuid: Uuid) -> Vec<u8> {
        let mut wire = Vec::new();
        let (uuid_hi, uuid_lo) = uuid.as_u64_pair();

        write_header(
            &mut wire,
            &[
                ("b", "Bool"),
                ("i8", "Int8"),
                ("i16", "Int16"),
                ("i32", "Int32"),
                ("i64", "Int64"),
                ("i128", "Int128"),
                ("u8", "UInt8"),
                ("u16", "UInt16"),
                ("u32", "UInt32"),
                ("u64", "UInt64"),
                ("u128", "UInt128"),
                ("f32", "Float32"),
                ("f64", "Float64"),
                ("s", "LowCardinality(String)"),
                ("fs", "FixedString(3)"),
                ("opt", "Nullable(String)"),
                ("arr", "Array(Nullable(Int32))"),
                ("d", "Date"),
                ("d32", "Date32"),
                ("dt", "DateTime"),
                ("dt64", "DateTime64(3, 'UTC')"),
                ("uid", "UUID"),
                ("dec", "Decimal(10, 2)"),
                ("nothing", "Nullable(Nothing)"),
            ],
        );

        // Row 1
        wire.push(1);
        wire.extend_from_slice(&(-8i8).to_le_bytes());
        wire.extend_from_slice(&(-16i16).to_le_bytes());
        wire.extend_from_slice(&(-32i32).to_le_bytes());
        wire.extend_from_slice(&(-64i64).to_le_bytes());
        wire.extend_from_slice(&(-128i128).to_le_bytes());
        wire.extend_from_slice(&8u8.to_le_bytes());
        wire.extend_from_slice(&16u16.to_le_bytes());
        wire.extend_from_slice(&32u32.to_le_bytes());
        wire.extend_from_slice(&64u64.to_le_bytes());
        wire.extend_from_slice(&128u128.to_le_bytes());
        wire.extend_from_slice(&1.5f32.to_le_bytes());
        wire.extend_from_slice(&2.25f64.to_le_bytes());
        write_str(&mut wire, "hello world");
        wire.extend_from_slice(b"abc");
        wire.push(0);
        write_str(&mut wire, "present");
        write_varint(&mut wire, 3);
        wire.push(0);
        wire.extend_from_slice(&10i32.to_le_bytes());
        wire.push(1);
        wire.push(0);
        wire.extend_from_slice(&20i32.to_le_bytes());
        wire.extend_from_slice(&19_716u16.to_le_bytes());
        wire.extend_from_slice(&(-1i32).to_le_bytes());
        wire.extend_from_slice(&1_703_518_200u32.to_le_bytes());
        wire.extend_from_slice(&1_703_518_200_123i64.to_le_bytes());
        wire.extend_from_slice(&uuid_hi.to_le_bytes());
        wire.extend_from_slice(&uuid_lo.to_le_bytes());
        wire.extend_from_slice(&12_345i64.to_le_bytes());
        wire.push(1);

        // Row 2
        wire.push(0);
        wire.extend_from_slice(&1i8.to_le_bytes());
        wire.extend_from_slice(&2i16.to_le_bytes());
        wire.extend_from_slice(&3i32.to_le_bytes());
        wire.extend_from_slice(&4i64.to_le_bytes());
        wire.extend_from_slice(&5i128.to_le_bytes());
        wire.extend_from_slice(&6u8.to_le_bytes());
        wire.extend_from_slice(&7u16.to_le_bytes());
        wire.extend_from_slice(&8u32.to_le_bytes());
        wire.extend_from_slice(&9u64.to_le_bytes());
        wire.extend_from_slice(&10u128.to_le_bytes());
        wire.extend_from_slice(&0.5f32.to_le_bytes());
        wire.extend_from_slice(&0.25f64.to_le_bytes());
        write_str(&mut wire, "");
        wire.extend_from_slice(b"xyz");
        wire.push(1);
        write_varint(&mut wire, 0);
        wire.extend_from_slice(&0u16.to_le_bytes());
        wire.extend_from_slice(&0i32.to_le_bytes());
        wire.extend_from_slice(&0u32.to_le_bytes());
        wire.extend_from_slice(&0i64.to_le_bytes());
        wire.extend_from_slice(&0u64.to_le_bytes());
        wire.extend_from_slice(&0u64.to_le_bytes());
        wire.extend_from_slice(&0i64.to_le_bytes());
        wire.push(1);
        wire
    }

    fn assert_row0_scalars(r0: &dyn Row) -> Result<()> {
        assert!(r0.get::<bool>(0)?);
        assert_eq!(r0.get::<i8>(1)?, -8);
        assert_eq!(r0.get::<i16>(2)?, -16);
        assert_eq!(r0.get::<i32>(3)?, -32);
        assert_eq!(r0.get::<i64>(4)?, -64);
        assert_eq!(r0.get::<i128>(5)?, -128);
        assert_eq!(r0.get::<u8>(6)?, 8);
        assert_eq!(r0.get::<u16>(7)?, 16);
        assert_eq!(r0.get::<u32>(8)?, 32);
        assert_eq!(r0.get::<u64>(9)?, 64);
        assert_eq!(r0.get::<u128>(10)?, 128);
        assert!((r0.get::<f32>(11)? - 1.5).abs() < f32::EPSILON);
        assert!((r0.get::<f64>(12)? - 2.25).abs() < f64::EPSILON);
        Ok(())
    }

    fn assert_row0_complex(r0: &dyn Row, uuid: Uuid) -> Result<()> {
        assert_eq!(r0.get::<&str>(13)?, "hello world");
        assert_eq!(r0.get::<&str>(14)?, "abc");
        assert_eq!(r0.get::<Option<&str>>(15)?, Some("present"));
        assert_eq!(
            r0.get::<Value>(16)?,
            Value::Array(vec![Value::I32(10), Value::Null, Value::I32(20)])
        );
        assert_eq!(r0.get::<Date>(17)?, Date::constant(2023, 12, 25));
        assert_eq!(r0.get::<Date>(18)?, Date::constant(1969, 12, 31));
        assert_eq!(
            r0.get::<DateTime>(19)?,
            DateTime::constant(2023, 12, 25, 15, 30, 0, 0)
        );
        assert_eq!(
            r0.get::<DateTime>(20)?,
            DateTime::constant(2023, 12, 25, 15, 30, 0, 123_000_000)
        );
        assert_eq!(r0.get::<Uuid>(21)?, uuid);
        assert_eq!(r0.get::<Decimal>(22)?, Decimal::new(12_345, 2));
        assert_eq!(r0.get_ref(23)?, ValueRef::Null);
        Ok(())
    }

    #[test]
    fn test_row_binary_all_types_and_chunk_splits() -> Result<()> {
        let uuid = Uuid::from_u128(0x417d_dc5d_e556_4d27_95dd_a34d_84e4_6a50);
        let wire = build_all_types_wire(uuid);

        // Feed 1 byte at a time to test EVERY possible chunk boundary (mid-header, mid-varint,
        // mid-string, mid-int, mid-array).
        let mut header_buf = Vec::new();
        let mut parsed = None;
        let mut fed = 0usize;
        for &byte in &wire {
            header_buf.push(byte);
            fed += 1;
            if let Ok((schema, col_types, end)) = parse_header(&header_buf) {
                parsed = Some((schema, col_types, end));
                break;
            }
        }
        let (schema, col_types, header_end) =
            parsed.ok_or_else(|| Error::decode("header not parsed".to_string()))?;
        assert_eq!(header_end, fed);
        assert_eq!(schema.len(), 24);

        let mut decoder = RowBinaryDecoder::new(schema, col_types, Vec::new(), 0);
        for &byte in &wire[fed..] {
            decoder.push_bytes(&[byte])?;
            let _ = decoder.decode_step()?;
        }
        let chunk = decoder.finish_eof()?.expect("expected decoded chunk");
        assert_eq!(chunk.row_count(), 2);

        let r0 = chunk.row_view(0).expect("expected row 0");
        assert_row0_scalars(&r0)?;
        assert_row0_complex(&r0, uuid)?;

        let r1 = chunk.row_view(1).expect("expected row 1");
        assert!(!r1.get::<bool>(0)?);
        assert_eq!(r1.get::<Option<&str>>(15)?, None);
        assert_eq!(r1.get::<Value>(16)?, Value::Array(Vec::new()));
        Ok(())
    }

    #[tokio::test]
    async fn test_live_http_streaming_row_binary() -> Result<()> {
        let mut payload = Vec::new();
        write_header(&mut payload, &[("id", "Int64"), ("name", "String")]);
        let total_rows = 2_500i64;
        for i in 0..total_rows {
            payload.extend_from_slice(&i.to_le_bytes());
            write_str(&mut payload, &format!("user_{i}"));
        }

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 4096];
            let _ = socket.read(&mut req_buf).await.expect("read request");
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            socket
                .write_all(header.as_bytes())
                .await
                .expect("write header");
            // Stream in small uneven chunks to verify incremental HTTP chunk reassembly.
            for chunk in payload.chunks(37) {
                socket.write_all(chunk).await.expect("write chunk");
            }
            socket.shutdown().await.expect("shutdown");
        });

        let url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut conn = Driver.connect(&url).await?;
        let mut res = conn.query("SELECT id, name FROM users", ()).await?;
        assert_eq!(res.schema().len(), 2);
        assert_eq!(res.schema().column(0).map(ColumnInfo::name), Some("id"));

        let mut count = 0i64;
        while let Some(row) = res.next().await? {
            assert_eq!(row.get::<i64>(0)?, count);
            assert_eq!(row.get::<&str>(1)?, format!("user_{count}"));
            count += 1;
        }
        assert_eq!(count, total_rows);
        server.await.map_err(Error::io_from)?;
        Ok(())
    }

    #[tokio::test]
    async fn test_live_http_streaming_batches() -> Result<()> {
        let mut payload = Vec::new();
        write_header(&mut payload, &[("n", "Int64")]);
        for i in 0..2_050i64 {
            payload.extend_from_slice(&i.to_le_bytes());
        }

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 4096];
            let _ = socket.read(&mut req_buf).await.expect("read request");
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                payload.len()
            );
            socket
                .write_all(header.as_bytes())
                .await
                .expect("write header");
            socket.write_all(&payload).await.expect("write body");
            socket.shutdown().await.expect("shutdown");
        });

        let url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut conn = Driver.connect(&url).await?;
        let mut res = conn.query("SELECT n FROM numbers(2050)", ()).await?;

        let mut batch_sizes = Vec::new();
        while let Some(batch) = res.next_batch().await? {
            batch_sizes.push(batch.num_rows());
        }
        assert_eq!(batch_sizes, vec![1024, 1024, 2]);
        server.await.map_err(Error::io_from)?;
        Ok(())
    }

    #[test]
    fn test_parse_ch_type_all_variants_and_data_types() -> Result<()> {
        let cases: &[(&str, ChType, DataType)] = &[
            ("Nothing", ChType::Nothing, DataType::Null),
            ("Bool", ChType::Bool, DataType::Bool),
            ("Int8", ChType::Int8, DataType::I8),
            ("Int16", ChType::Int16, DataType::I16),
            ("Int32", ChType::Int32, DataType::I32),
            ("Int64", ChType::Int64, DataType::I64),
            ("Int128", ChType::Int128, DataType::I128),
            ("UInt8", ChType::UInt8, DataType::U8),
            ("UInt16", ChType::UInt16, DataType::U16),
            ("UInt32", ChType::UInt32, DataType::U32),
            ("UInt64", ChType::UInt64, DataType::U64),
            ("UInt128", ChType::UInt128, DataType::U128),
            ("Float32", ChType::Float32, DataType::F32),
            ("Float64", ChType::Float64, DataType::F64),
            ("String", ChType::String, DataType::Str),
            ("FixedString(4)", ChType::FixedString(4), DataType::Str),
            ("Date", ChType::Date, DataType::Date),
            ("Date32", ChType::Date32, DataType::Date),
            ("DateTime", ChType::DateTime, DataType::DateTime),
            ("DateTime('UTC')", ChType::DateTimeTz, DataType::DateTime),
            ("DateTime64(0)", ChType::DateTime64(0), DataType::DateTime),
            (
                "DateTime64(3, 'UTC')",
                ChType::DateTime64Tz(3),
                DataType::DateTime,
            ),
            ("DateTime64(6)", ChType::DateTime64(6), DataType::DateTime),
            ("DateTime64(9)", ChType::DateTime64(9), DataType::DateTime),
            ("UUID", ChType::Uuid, DataType::Uuid),
            ("Decimal32(2)", ChType::Decimal32(2), DataType::Decimal),
            ("Decimal64(4)", ChType::Decimal64(4), DataType::Decimal),
            ("Decimal128(6)", ChType::Decimal128(6), DataType::Decimal),
            ("Decimal256(8)", ChType::Decimal256(8), DataType::Str),
            ("Decimal(50, 10)", ChType::Decimal256(10), DataType::Str),
            ("IPv4", ChType::Ipv4, DataType::Str),
            ("IPv6", ChType::Ipv6, DataType::Str),
            (
                "Enum8('a' = 1, 'b\\'c,d' = -2, 'e\\\\f' = 3)",
                ChType::Enum8(vec![
                    (1, "a".to_string()),
                    (-2, "b'c,d".to_string()),
                    (3, "e\\f".to_string()),
                ]),
                DataType::Str,
            ),
            (
                "Enum16('x' = 1000, 'y' = -1000)",
                ChType::Enum16(vec![(1000, "x".to_string()), (-1000, "y".to_string())]),
                DataType::Str,
            ),
            (
                "Tuple(id Int32, name Nullable(String), Array(Int8))",
                ChType::Tuple(vec![
                    ChType::Int32,
                    ChType::Nullable(Box::new(ChType::String)),
                    ChType::Array(Box::new(ChType::Int8)),
                ]),
                DataType::Array,
            ),
            (
                "Map(String, Int64)",
                ChType::Map(Box::new(ChType::String), Box::new(ChType::Int64)),
                DataType::Map,
            ),
            (
                "SimpleAggregateFunction(anyLast, Nullable(String))",
                ChType::Nullable(Box::new(ChType::String)),
                DataType::Str,
            ),
        ];

        for (raw, expected, expected_dt) in cases {
            let parsed = parse_ch_type(raw)?;
            assert_eq!(&parsed, expected, "mismatch for {raw}");
            assert_eq!(parsed.data_type(), *expected_dt, "data_type for {raw}");
        }
        assert!(parse_ch_type("Nullable(Int32)")?.is_nullable());
        assert!(!parse_ch_type("Int32")?.is_nullable());
        assert_eq!(parse_column_type("Bad)(Type"), (None, "Bad)(Type"));
        Ok(())
    }

    #[test]
    fn test_parse_ch_type_errors() {
        let invalid = [
            "UnknownType",
            "Nested(a Int32)",
            "FixedString(not_a_num)",
            "DateTime64(10)",
            "DateTime64(bad)",
            "Decimal32(bad)",
            "Decimal64(bad)",
            "Decimal128(bad)",
            "Decimal256(bad)",
            "Decimal(0, 0)",
            "Decimal(77, 0)",
            "Decimal(bad, 2)",
            "Decimal(10, bad)",
            "Map(String)",
            "Map(String, Int32, Int64)",
            "Enum8('a' = 999)",
            "Enum8('missing_equals')",
            "Enum16('a' = 99999)",
            "Enum16('missing_equals')",
            "SimpleAggregateFunction(only_one)",
        ];
        for bad in invalid {
            assert!(parse_ch_type(bad).is_err(), "expected error for {bad}");
        }
    }

    #[test]
    fn test_low_level_readers_and_varint_errors() {
        // Multi-byte varint round-trip
        let mut buf = Vec::new();
        write_varint(&mut buf, 16_384);
        let mut pos = 0;
        assert_eq!(read_varint(&buf, &mut pos).ok(), Some(16_384));

        // Empty buffer -> NeedMore
        pos = 0;
        assert!(matches!(read_varint(&[], &mut pos), Err(ReadErr::NeedMore)));

        // Overflow at shift == 63 with byte > 1
        let overflow = [0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02];
        pos = 0;
        assert!(matches!(
            read_varint(&overflow, &mut pos),
            Err(ReadErr::Malformed(_))
        ));

        // Overflow past shift >= 64
        let overflow_long = [0x80u8; 11];
        pos = 0;
        assert!(matches!(
            read_varint(&overflow_long, &mut pos),
            Err(ReadErr::Malformed(_))
        ));

        // read_bytes overflow
        let mut max_pos = usize::MAX;
        assert!(matches!(
            read_bytes(&[1, 2, 3], &mut max_pos, 1),
            Err(ReadErr::Malformed(_))
        ));

        // read_str invalid UTF-8
        let mut invalid_utf8 = Vec::new();
        write_bytes_len_prefixed(&mut invalid_utf8, &[0xff, 0xfe]);
        pos = 0;
        assert!(matches!(
            read_str(&invalid_utf8, &mut pos),
            Err(ReadErr::Malformed(_))
        ));

        // parse_header with unsupported type
        let mut bad_hdr = Vec::new();
        write_header(&mut bad_hdr, &[("x", "UnsupportedType")]);
        assert!(matches!(parse_header(&bad_hdr), Err(ReadErr::Malformed(_))));
    }

    fn build_extended_top_level_wire() -> Vec<u8> {
        let mut wire = Vec::new();
        write_header(
            &mut wire,
            &[
                ("nothing", "Nothing"),
                ("raw_str", "String"),
                ("raw_fs", "FixedString(4)"),
                ("dt0", "DateTime64(0)"),
                ("dt6", "DateTime64(6)"),
                ("dt9", "DateTime64(9)"),
                ("dt3_neg", "DateTime64(3)"),
                ("dec32", "Decimal32(2)"),
                ("dec128", "Decimal128(6)"),
                ("dec128_big_scale", "Decimal128(30)"),
                ("dec256_zero", "Decimal256(0)"),
                ("dec256_neg", "Decimal256(4)"),
                ("dec256_small", "Decimal256(4)"),
                ("e8", "Enum8('alpha' = 1, 'beta' = -2)"),
                ("e8_unk", "Enum8('alpha' = 1)"),
                ("e16", "Enum16('hi' = 500)"),
                ("e16_unk", "Enum16('hi' = 500)"),
                ("v4", "IPv4"),
                ("v6", "IPv6"),
                ("tup", "Tuple(Int32, String, Nullable(Bool))"),
                ("mp", "Map(String, Int64)"),
            ],
        );

        // Nothing
        wire.push(0);
        // Invalid UTF-8 String & FixedString
        write_bytes_len_prefixed(&mut wire, &[0xff, 0xfe]);
        wire.extend_from_slice(&[0xff, 0xfe, 0xfd, 0xfc]);
        // DateTime64(0/6/9) and negative DateTime64(3)
        wire.extend_from_slice(&1_700_000_000i64.to_le_bytes());
        wire.extend_from_slice(&1_700_000_000_123_456i64.to_le_bytes());
        wire.extend_from_slice(&1_700_000_000_123_456_789i64.to_le_bytes());
        wire.extend_from_slice(&(-1_500i64).to_le_bytes());
        // Decimal32(2) = -12.34, Decimal128(6) = 1.000005, Decimal128(30) = -0.000...123
        wire.extend_from_slice(&(-1_234i32).to_le_bytes());
        wire.extend_from_slice(&1_000_005i128.to_le_bytes());
        wire.extend_from_slice(&(-123i128).to_le_bytes());
        // Decimal256(0) = 0
        wire.extend_from_slice(&[0u8; 32]);
        // Decimal256(4) = -123456 => -12.3456 (two's complement)
        let mut neg_dec256 = [0xffu8; 32];
        neg_dec256[..16].copy_from_slice(&(-123_456i128).to_le_bytes());
        wire.extend_from_slice(&neg_dec256);
        // Decimal256(4) = 42 => 0.0042
        let mut small_dec256 = [0u8; 32];
        small_dec256[..8].copy_from_slice(&42u64.to_le_bytes());
        wire.extend_from_slice(&small_dec256);
        // Enum8 known & unknown
        wire.extend_from_slice(&(-2i8).to_le_bytes());
        wire.extend_from_slice(&99i8.to_le_bytes());
        // Enum16 known & unknown
        wire.extend_from_slice(&500i16.to_le_bytes());
        wire.extend_from_slice(&(-7i16).to_le_bytes());
        // IPv4 & IPv6
        wire.extend_from_slice(&u32::from(Ipv4Addr::new(192, 168, 1, 42)).to_le_bytes());
        wire.extend_from_slice(&Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1).octets());
        // Tuple(Int32, String, Nullable(Bool))
        wire.extend_from_slice(&7i32.to_le_bytes());
        write_str(&mut wire, "tup");
        wire.push(0);
        wire.push(1);
        // Map(String, Int64)
        write_varint(&mut wire, 2);
        write_str(&mut wire, "a");
        wire.extend_from_slice(&10i64.to_le_bytes());
        write_str(&mut wire, "b");
        wire.extend_from_slice(&20i64.to_le_bytes());
        wire
    }

    #[test]
    fn test_row_binary_extended_top_level_types() -> Result<()> {
        let wire = build_extended_top_level_wire();
        let (schema, col_types, header_end) =
            parse_header(&wire).map_err(|e| Error::decode(format!("{e:?}")))?;
        let mut decoder = RowBinaryDecoder::new(schema, col_types, wire, header_end);
        let chunk = decoder.finish_eof()?.expect("expected chunk");
        let r = chunk.row_view(0).expect("expected row 0");

        assert_eq!(r.get_ref(0)?, ValueRef::Null);
        assert_eq!(r.get::<&[u8]>(1)?, &[0xff, 0xfe]);
        assert_eq!(r.get::<&[u8]>(2)?, &[0xff, 0xfe, 0xfd, 0xfc]);
        assert_eq!(
            r.get::<DateTime>(3)?,
            DateTime::constant(2023, 11, 14, 22, 13, 20, 0)
        );
        assert_eq!(
            r.get::<DateTime>(4)?,
            DateTime::constant(2023, 11, 14, 22, 13, 20, 123_456_000)
        );
        assert_eq!(
            r.get::<DateTime>(5)?,
            DateTime::constant(2023, 11, 14, 22, 13, 20, 123_456_789)
        );
        assert_eq!(
            r.get::<DateTime>(6)?,
            DateTime::constant(1969, 12, 31, 23, 59, 58, 500_000_000)
        );
        assert_eq!(r.get::<Decimal>(7)?, Decimal::new(-1_234, 2));
        assert_eq!(r.get::<Decimal>(8)?, Decimal::new(1_000_005, 6));
        assert_eq!(r.get::<&str>(9)?, "-0.000000000000000000000000000123");
        assert_eq!(r.get::<&str>(10)?, "0");
        assert_eq!(r.get::<&str>(11)?, "-12.3456");
        assert_eq!(r.get::<&str>(12)?, "0.0042");
        assert_eq!(r.get::<&str>(13)?, "beta");
        assert_eq!(r.get::<&str>(14)?, "99");
        assert_eq!(r.get::<&str>(15)?, "hi");
        assert_eq!(r.get::<&str>(16)?, "-7");
        assert_eq!(r.get::<&str>(17)?, "192.168.1.42");
        assert_eq!(r.get::<&str>(18)?, "2001:db8::1");
        assert_eq!(
            r.get::<Value>(19)?,
            Value::Array(vec![
                Value::I32(7),
                Value::String("tup".to_string()),
                Value::Bool(true),
            ])
        );
        let mut expected_map = IndexMap::new();
        expected_map.insert(Value::String("a".to_string()), Value::I64(10));
        expected_map.insert(Value::String("b".to_string()), Value::I64(20));
        assert_eq!(r.get::<Value>(20)?, Value::map(expected_map));
        Ok(())
    }

    fn build_nested_all_types_tuple_spec() -> &'static str {
        "Tuple(\
            Nothing, Nullable(Int32), Nullable(Int32), Bool, \
            Int8, Int16, Int32, Int64, Int128, \
            UInt8, UInt16, UInt32, UInt64, UInt128, \
            Float32, Float64, String, String, FixedString(3), FixedString(3), \
            Date, Date32, DateTime, DateTime64(3), UUID, \
            Decimal32(2), Decimal64(2), Decimal128(2), Decimal128(30), Decimal256(2), \
            Enum8('a' = 1), Enum8('a' = 1), Enum16('b' = 2), Enum16('b' = 2), \
            IPv4, IPv6, Array(Int8), Tuple(Bool, Int16), Map(String, UInt8)\
        )"
    }

    fn append_nested_all_types_row(wire: &mut Vec<u8>, uuid: Uuid) {
        let (hi, lo) = uuid.as_u64_pair();
        wire.push(0); // Nothing
        wire.push(0);
        wire.extend_from_slice(&42i32.to_le_bytes()); // Nullable(Int32) Some
        wire.push(1); // Nullable(Int32) Null
        wire.push(1); // Bool
        wire.extend_from_slice(&(-1i8).to_le_bytes());
        wire.extend_from_slice(&(-2i16).to_le_bytes());
        wire.extend_from_slice(&(-3i32).to_le_bytes());
        wire.extend_from_slice(&(-4i64).to_le_bytes());
        wire.extend_from_slice(&(-5i128).to_le_bytes());
        wire.extend_from_slice(&1u8.to_le_bytes());
        wire.extend_from_slice(&2u16.to_le_bytes());
        wire.extend_from_slice(&3u32.to_le_bytes());
        wire.extend_from_slice(&4u64.to_le_bytes());
        wire.extend_from_slice(&5u128.to_le_bytes());
        wire.extend_from_slice(&1.5f32.to_le_bytes());
        wire.extend_from_slice(&2.5f64.to_le_bytes());
        write_str(wire, "utf8");
        write_bytes_len_prefixed(wire, &[0xff, 0x00]);
        wire.extend_from_slice(b"abc");
        wire.extend_from_slice(&[0xff, 0xfe, 0xfd]);
        wire.extend_from_slice(&1u16.to_le_bytes());
        wire.extend_from_slice(&(-1i32).to_le_bytes());
        wire.extend_from_slice(&60u32.to_le_bytes());
        wire.extend_from_slice(&1_000i64.to_le_bytes());
        wire.extend_from_slice(&hi.to_le_bytes());
        wire.extend_from_slice(&lo.to_le_bytes());
        wire.extend_from_slice(&123i32.to_le_bytes());
        wire.extend_from_slice(&456i64.to_le_bytes());
        wire.extend_from_slice(&789i128.to_le_bytes());
        wire.extend_from_slice(&12i128.to_le_bytes());
        let mut d256 = [0u8; 32];
        d256[..8].copy_from_slice(&345u64.to_le_bytes());
        wire.extend_from_slice(&d256);
        wire.extend_from_slice(&1i8.to_le_bytes());
        wire.extend_from_slice(&9i8.to_le_bytes());
        wire.extend_from_slice(&2i16.to_le_bytes());
        wire.extend_from_slice(&9i16.to_le_bytes());
        wire.extend_from_slice(&u32::from(Ipv4Addr::LOCALHOST).to_le_bytes());
        wire.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        write_varint(wire, 2);
        wire.extend_from_slice(&10i8.to_le_bytes());
        wire.extend_from_slice(&20i8.to_le_bytes());
        wire.push(0);
        wire.extend_from_slice(&30i16.to_le_bytes());
        write_varint(wire, 1);
        write_str(wire, "k");
        wire.push(7);
    }

    #[test]
    fn test_decode_owned_value_all_nested_types() -> Result<()> {
        let uuid = Uuid::from_u128(0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10);
        let mut wire = Vec::new();
        write_header(&mut wire, &[("t", build_nested_all_types_tuple_spec())]);
        append_nested_all_types_row(&mut wire, uuid);

        let (schema, col_types, header_end) =
            parse_header(&wire).map_err(|e| Error::decode(format!("{e:?}")))?;
        let mut decoder = RowBinaryDecoder::new(schema, col_types, wire, header_end);
        let chunk = decoder.finish_eof()?.expect("expected chunk");
        let val = chunk.row_view(0).expect("expected row").get::<Value>(0)?;

        let items = val.as_ref().as_array().expect("expected nested tuple");
        assert_eq!(items.len(), 39);
        assert_nested_tuple_items(items, uuid);
        Ok(())
    }

    fn assert_nested_tuple_items(items: &[Value], uuid: Uuid) {
        assert_eq!(items.len(), 39);
        assert_eq!(items[0], Value::Null);
        assert_eq!(items[1], Value::I32(42));
        assert_eq!(items[2], Value::Null);
        assert_eq!(items[3], Value::Bool(true));
        assert_eq!(items[16], Value::String("utf8".to_string()));
        assert_eq!(items[17], Value::Bytes(vec![0xff, 0x00]));
        assert_eq!(items[18], Value::String("abc".to_string()));
        assert_eq!(items[19], Value::Bytes(vec![0xff, 0xfe, 0xfd]));
        assert_eq!(items[24], Value::Uuid(uuid));
        assert_eq!(items[25], Value::Decimal(Decimal::new(123, 2)));
        assert_eq!(items[26], Value::Decimal(Decimal::new(456, 2)));
        assert_eq!(items[27], Value::Decimal(Decimal::new(789, 2)));
        assert_eq!(
            items[28],
            Value::String("0.000000000000000000000000000012".to_string())
        );
        assert_eq!(items[29], Value::String("3.45".to_string()));
        assert_eq!(items[30], Value::String("a".to_string()));
        assert_eq!(items[31], Value::String("9".to_string()));
        assert_eq!(items[32], Value::String("b".to_string()));
        assert_eq!(items[33], Value::String("9".to_string()));
        assert_eq!(items[34], Value::String("127.0.0.1".to_string()));
        assert_eq!(items[35], Value::String("::1".to_string()));
        assert_eq!(items[36], Value::Array(vec![Value::I8(10), Value::I8(20)]));
        assert_eq!(
            items[37],
            Value::Array(vec![Value::Bool(false), Value::I16(30)])
        );
        let mut expected_map = IndexMap::new();
        expected_map.insert(Value::String("k".to_string()), Value::U8(7));
        assert_eq!(items[38], Value::map(expected_map));
    }

    #[test]
    fn test_decode_and_decoder_error_paths() -> Result<()> {
        let nullable_i32 = ChType::Nullable(Box::new(ChType::Int32));
        let mut col_buf = ColumnBuffer::with_type_and_capacity(DataType::I32, 4);

        // Invalid nullable marker & EOF in decode_into_column
        let mut budget = MAX_CHUNK_ELEMENTS;
        let mut pos = 0;
        assert!(
            decode_into_column(&[2], &mut pos, &nullable_i32, &mut col_buf, &mut budget).is_err()
        );
        pos = 0;
        assert!(
            decode_into_column(&[], &mut pos, &nullable_i32, &mut col_buf, &mut budget).is_err()
        );
        pos = 0;
        assert!(
            decode_into_column(&[1, 2], &mut pos, &ChType::Int32, &mut col_buf, &mut budget)
                .is_err()
        );

        // Invalid nullable marker & EOF in decode_owned_value
        pos = 0;
        assert!(decode_owned_value(&[2], &mut pos, &nullable_i32, &mut budget).is_err());
        pos = 0;
        assert!(decode_owned_value(&[], &mut pos, &nullable_i32, &mut budget).is_err());
        pos = 0;
        assert!(decode_owned_value(&[1, 2], &mut pos, &ChType::Int32, &mut budget).is_err());

        // Out-of-range Date32
        let mut date_buf = ColumnBuffer::with_type_and_capacity(DataType::Date, 2);
        pos = 0;
        assert!(
            decode_into_column(
                &i32::MAX.to_le_bytes(),
                &mut pos,
                &ChType::Date32,
                &mut date_buf,
                &mut budget
            )
            .is_err()
        );
        pos = 0;
        assert!(
            decode_owned_value(
                &i32::MAX.to_le_bytes(),
                &mut pos,
                &ChType::Date32,
                &mut budget
            )
            .is_err()
        );

        // Out-of-range timestamp
        assert!(unix_secs_nanos_to_datetime(i64::MAX, 0).is_err());

        // RowBinaryDecoder edge cases: empty col_types, push_bytes(&[]), compact branches,
        // malformed nullable in skip_row, trailing truncated bytes, large compaction threshold.
        let mut empty_dec = RowBinaryDecoder::new(ResultSchema::empty(), Vec::new(), Vec::new(), 0);
        empty_dec.push_bytes(&[])?;
        empty_dec.compact();
        assert!(empty_dec.decode_step()?.is_none());
        assert!(empty_dec.finish_eof()?.is_none());

        let schema = ResultSchema::from_names(["x"]);
        let mut bad_dec = RowBinaryDecoder::new(
            Arc::clone(&schema),
            vec![nullable_i32],
            vec![2u8, 0, 0, 0, 0],
            0,
        );
        assert!(bad_dec.decode_step().is_err());

        let mut trunc_dec =
            RowBinaryDecoder::new(Arc::clone(&schema), vec![ChType::Int32], vec![1, 2], 0);
        assert!(trunc_dec.finish_eof().is_err());

        // Large payload exceeding COMPACT_THRESHOLD (64 KiB) to cover mid-stream compact()
        let big_str = "x".repeat(400);
        let mut big_buf = Vec::new();
        for _ in 0..200 {
            write_str(&mut big_buf, &big_str);
        }
        let mut big_dec = RowBinaryDecoder::new(schema, vec![ChType::String], big_buf, 0);
        let chunk = big_dec.finish_eof()?.expect("expected chunk");
        assert_eq!(chunk.row_count(), 200);
        // Out-of-range Date32 in columnar decode_cell path + ReadErr::Malformed
        let mut bad_date32 = RowBinaryDecoder::new(
            ResultSchema::from_names(["d"]),
            vec![ChType::Date32],
            i32::MAX.to_le_bytes().to_vec(),
            0,
        );
        assert!(bad_date32.finish_eof().is_err());
        let mut bad_nested = RowBinaryDecoder::new(
            ResultSchema::from_names(["a"]),
            vec![ChType::Array(Box::new(ChType::Nullable(Box::new(
                ChType::Int32,
            ))))],
            vec![1u8, 2u8],
            0,
        );
        assert!(bad_nested.finish_eof().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_live_http_edge_cases_empty_errors_and_early_stop() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let mut truncated_body = Vec::new();
        write_header(&mut truncated_body, &[("id", "Int64")]);
        truncated_body.extend_from_slice(&[1, 2, 3]); // truncated 8-byte i64

        let mut bad_header = Vec::new();
        write_header(&mut bad_header, &[("x", "NoSuchType")]);

        let mut multi_row = Vec::new();
        write_header(&mut multi_row, &[("id", "Int64")]);
        for i in 0..5i64 {
            multi_row.extend_from_slice(&i.to_le_bytes());
        }

        let server = tokio::spawn(async move {
            // 1: empty 200 OK body
            let (mut s, _) = listener.accept().await.expect("accept 1");
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "200 OK", &[]).await;

            // 2: truncated header
            let (mut s, _) = listener.accept().await.expect("accept 2");
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "200 OK", &[1, 5, b'a']).await;

            // 3: malformed header type
            let (mut s, _) = listener.accept().await.expect("accept 3");
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "200 OK", &bad_header).await;

            // 4: truncated row body
            let (mut s, _) = listener.accept().await.expect("accept 4");
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "200 OK", &truncated_body).await;

            // 5: early stop + debug + pre-advance current_row/current_batch
            let (mut s, _) = listener.accept().await.expect("accept 5");
            let _ = read_http_request(&mut s).await;
            write_http_response(&mut s, "200 OK", &multi_row).await;
        });

        let url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut conn = Driver.connect(&url).await?;

        // 1: empty body
        let mut empty_res = conn.query("SELECT 1", ()).await?;
        assert!(empty_res.schema().is_empty());
        assert!(empty_res.current_row().is_none());
        assert!(empty_res.current_batch().is_none());
        assert!(format!("{empty_res:?}").contains("ClickHouseQueryResult"));
        assert!(empty_res.next().await?.is_none());
        assert!(empty_res.next_batch().await?.is_none());
        drop(empty_res);

        // 2: truncated header
        assert!(conn.query("SELECT 2", ()).await.is_err());

        // 3: malformed header
        assert!(conn.query("SELECT 3", ()).await.is_err());

        // 4: truncated row body
        let mut trunc_res = conn.query("SELECT 4", ()).await?;
        assert!(trunc_res.next().await.is_err());
        assert!(trunc_res.next_batch().await?.is_none());
        drop(trunc_res);

        // 5: early stop after 1 row
        let mut res = conn.query("SELECT 5", ()).await?;
        assert!(res.current_row().is_none());
        assert!(res.current_typed_row().is_none());
        assert!(res.current_batch().is_none());
        let first = res.next().await?.expect("expected first row");
        assert_eq!(first.get::<i64>(0)?, 0);
        drop(res);

        // Malformed LEB128 varint errors in decode_into_column and decode_owned_value
        let mut bad_col = ColumnBuffer::with_type_and_capacity(ChType::String.data_type(), 1);
        let mut budget = MAX_CHUNK_ELEMENTS;
        let mut p1 = 0usize;
        assert!(
            decode_into_column(
                &[0x80; 11],
                &mut p1,
                &ChType::String,
                &mut bad_col,
                &mut budget
            )
            .is_err()
        );
        let mut p2 = 0usize;
        assert!(decode_owned_value(&[0x80; 11], &mut p2, &ChType::String, &mut budget).is_err());

        assert!(server.await.is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn test_clickhouse_cursor_state_transitions() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        // 1026 rows -> chunk 1 has 1024 rows (0..1024), chunk 2 has 2 rows (1024, 1025)
        let mut two_chunk_body = Vec::new();
        write_header(&mut two_chunk_body, &[("id", "Int64")]);
        for i in 0..1026i64 {
            two_chunk_body.extend_from_slice(&i.to_le_bytes());
        }
        let body_clone = two_chunk_body.clone();

        let server = tokio::spawn(async move {
            let (mut s1, _) = listener.accept().await.expect("accept 1");
            let _ = read_http_request(&mut s1).await;
            write_http_response(&mut s1, "200 OK", &two_chunk_body).await;

            let (mut s2, _) = listener.accept().await.expect("accept 2");
            let _ = read_http_request(&mut s2).await;
            write_http_response(&mut s2, "200 OK", &body_clone).await;
        });

        let url = format!("clickhouse://127.0.0.1:{}?scheme=http", addr.port());
        let mut conn = Driver.connect(&url).await?;

        // 1. Batch -> Row transition skips already-yielded chunk 1 and yields row 0 of chunk 2
        let mut res = conn.query("SELECT id FROM t", ()).await?;
        assert!(res.current_row().is_none());
        assert!(res.current_typed_row().is_none());
        assert!(res.current_batch().is_none());

        let batch1 = res.next_batch().await?.expect("chunk 1");
        assert_eq!(batch1.num_rows(), 1024);
        assert!(res.current_batch().is_some());
        assert!(res.current_row().is_none());
        assert!(res.current_typed_row().is_none());

        let row = res.next().await?.expect("first row of chunk 2");
        assert_eq!(row.get::<i64>(0)?, 1024);
        assert!(res.current_row().is_some());
        assert!(res.current_typed_row().is_some());
        assert!(res.current_batch().is_none());

        // Switching to batch mid-chunk must fail with Decode error without dropping row 1025
        let err = res
            .next_batch()
            .await
            .expect_err("mid-chunk switch must fail");
        assert!(matches!(err.kind(), rsql_driver::ErrorKind::Decode(_)));

        let last_row = res.next().await?.expect("second row of chunk 2");
        assert_eq!(last_row.get::<i64>(0)?, 1025);
        assert!(res.next_batch().await?.is_none());
        assert!(res.current_row().is_none());
        assert!(res.current_typed_row().is_none());
        assert!(res.current_batch().is_none());
        drop(res);

        // 2. Row -> Batch at exact chunk boundary yields chunk 2 cleanly
        let mut res2 = conn.query("SELECT id FROM t", ()).await?;
        for expected in 0..1024i64 {
            let r = res2.next().await?.expect("row");
            assert_eq!(r.get::<i64>(0)?, expected);
        }
        let batch2 = res2.next_batch().await?.expect("chunk 2");
        assert_eq!(batch2.num_rows(), 2);
        assert!(res2.current_batch().is_some());
        assert!(res2.current_row().is_none());
        assert!(res2.next().await?.is_none());
        drop(res2);

        server.await.map_err(Error::io_from)?;
        Ok(())
    }

    #[test]
    fn test_exact_chunk_at_eof_and_inconsistent_schema() -> Result<()> {
        let mut decoder = RowBinaryDecoder::new(
            ResultSchema::from_names(["id"]),
            vec![ChType::UInt8],
            vec![42; CHUNK_ROWS],
            0,
        );
        let chunk = decoder.finish_eof()?.expect("one full chunk");
        assert_eq!(chunk.row_count(), CHUNK_ROWS);
        assert_eq!(decoder.buf, Vec::<u8>::new());
        assert_eq!(decoder.pos, 0);
        assert!(decoder.finish_eof()?.is_none());
        let mut bad = RowBinaryDecoder::new(ResultSchema::empty(), vec![ChType::UInt8], vec![1], 0);
        assert!(bad.finish_eof().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn test_read_chunked_and_incomplete_http_requests() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        for request in [
            "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx\r\n0\r\n\r\n",
            "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nx",
            "POST / HTTP/1.1\r\nContent-Length: 4\r\n\r\nx",
            "GET /",
        ] {
            let mut client = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
            let (mut socket, _) = listener.accept().await?;
            client.write_all(request.as_bytes()).await?;
            client.shutdown().await?;
            assert_eq!(read_http_request(&mut socket).await, request);
        }
        Ok(())
    }

    #[tokio::test]
    async fn interrupted_response_after_header_is_terminal() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (release, wait) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            drop(read_http_request(&mut socket).await);
            let mut body = Vec::new();
            write_header(&mut body, &[("id", "Int64")]);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\n\r\n")
                .await
                .unwrap();
            socket.write_all(&body).await.unwrap();
            wait.await.unwrap();
            socket.shutdown().await.unwrap();
        });
        let mut conn = Driver
            .connect(&format!("clickhouse://{addr}?scheme=http"))
            .await?;
        let mut rows = conn.query("SELECT id", ()).await?;
        release.send(()).unwrap();
        assert!(rows.next().await.is_err());
        assert!(rows.next().await?.is_none());
        server.await.unwrap();
        Ok(())
    }

    #[test]
    fn split_empty_and_trailing_arguments() {
        assert_eq!(split_top_level_args(""), Vec::<&str>::new());
        assert_eq!(split_top_level_args("UInt8, "), ["UInt8"]);
    }

    #[test]
    fn lengths_must_fit_the_target_word_size() {
        let raw = u64::from(u32::MAX) + 1;
        assert!(
            matches!(checked_len::<u32>(raw), Err(ReadErr::Malformed(message)) if message.contains("overflows u32"))
        );
        assert_eq!(checked_len::<u64>(raw).expect("fits 64 bits"), raw);
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "comprehensive RowBinary DoS and chunk-budget regression test"
    )]
    fn test_malformed_rowbinary_dos_protections() {
        // 1. Out-of-bounds Decimal scales rejected at type-parse time
        assert!(parse_ch_type("Decimal32(10)").is_err());
        assert!(parse_ch_type("Decimal64(19)").is_err());
        assert!(parse_ch_type("Decimal128(39)").is_err());
        assert!(parse_ch_type("Decimal256(77)").is_err());
        assert!(parse_ch_type("Decimal256(4294967295)").is_err());
        assert!(parse_ch_type("Decimal(10, 15)").is_err());
        assert!(parse_ch_type("Decimal32(9)").is_ok());
        assert!(parse_ch_type("Decimal64(18)").is_ok());
        assert!(parse_ch_type("Decimal128(38)").is_ok());
        assert!(parse_ch_type("Decimal256(76)").is_ok());

        // 2. Unvalidated huge num_cols in parse_header rejected without OOM panic
        let mut huge_header = Vec::new();
        write_varint(&mut huge_header, u64::try_from(MAX_COLUMNS + 1).unwrap());
        assert!(matches!(
            parse_header(&huge_header),
            Err(ReadErr::Malformed(_))
        ));

        let mut max_u64_header = Vec::new();
        write_varint(&mut max_u64_header, u64::MAX);
        assert!(matches!(
            parse_header(&max_u64_header),
            Err(ReadErr::Malformed(_))
        ));

        // 3. Zero-width container element bombs rejected cleanly without OOM or CPU spin
        let mut huge_zero_width = Vec::new();
        write_varint(
            &mut huge_zero_width,
            u64::try_from(MAX_ZERO_WIDTH_ELEMENTS + 1).unwrap(),
        );

        for zero_width_type in [
            ChType::Array(Box::new(ChType::Tuple(vec![]))),
            ChType::Array(Box::new(ChType::FixedString(0))),
            ChType::Map(
                Box::new(ChType::Tuple(vec![])),
                Box::new(ChType::Tuple(vec![])),
            ),
        ] {
            let mut pos = 0;
            let mut budget = MAX_CHUNK_ELEMENTS;
            let mut byte_budget = MAX_CHUNK_BYTES;
            assert!(matches!(
                skip_value(
                    &huge_zero_width,
                    &mut pos,
                    &zero_width_type,
                    &mut budget,
                    &mut byte_budget
                ),
                Err(ReadErr::Malformed(_))
            ));
            let mut decoder = RowBinaryDecoder::new(
                ResultSchema::from_names(["c"]),
                vec![zero_width_type],
                huge_zero_width.clone(),
                0,
            );
            assert!(decoder.decode_step().is_err());
        }

        // 3b. Multi-row container query exceeding MAX_CHUNK_ELEMENTS across < CHUNK_ROWS flushes
        // a bounded partial chunk (never exceeding MAX_CHUNK_ELEMENTS in one chunk) and streams
        // remaining rows cleanly into the next chunk (HIGH-20).
        let mut multi_row_zero_width = Vec::new();
        for _ in 0..20 {
            write_varint(
                &mut multi_row_zero_width,
                u64::try_from(MAX_ZERO_WIDTH_ELEMENTS).unwrap(),
            );
        }
        let mut multi_dec = RowBinaryDecoder::new(
            ResultSchema::from_names(["c"]),
            vec![ChType::Array(Box::new(ChType::FixedString(0)))],
            multi_row_zero_width,
            0,
        );
        let chunk1 = multi_dec
            .decode_step()
            .expect("should flush partial chunk on budget boundary")
            .expect("partial chunk should be non-empty");
        assert_eq!(
            chunk1.row_count(),
            MAX_CHUNK_ELEMENTS / MAX_ZERO_WIDTH_ELEMENTS
        );
        let chunk2 = multi_dec
            .finish_eof()
            .expect("remaining rows should stream cleanly")
            .expect("final chunk should contain remaining rows");
        assert_eq!(chunk1.row_count() + chunk2.row_count(), 20);

        // 3c. Nested zero-width container bomb Array(Array(FixedString(0)))
        let mut nested_bomb = Vec::new();
        write_varint(&mut nested_bomb, 20);
        for _ in 0..20 {
            write_varint(
                &mut nested_bomb,
                u64::try_from(MAX_ZERO_WIDTH_ELEMENTS).unwrap(),
            );
        }
        let mut nested_dec = RowBinaryDecoder::new(
            ResultSchema::from_names(["c"]),
            vec![ChType::Array(Box::new(ChType::Array(Box::new(
                ChType::FixedString(0),
            ))))],
            nested_bomb,
            0,
        );
        assert!(nested_dec.decode_step().is_err());

        // 4. Huge non-zero-width array count with empty remaining buffer returns NeedMore, not OOM
        let mut big_int_array = Vec::new();
        write_varint(&mut big_int_array, 500_000);
        let mut pos = 0;
        let mut budget = MAX_CHUNK_ELEMENTS;
        let mut byte_budget = MAX_CHUNK_BYTES;
        assert!(matches!(
            skip_value(
                &big_int_array,
                &mut pos,
                &ChType::Array(Box::new(ChType::Int32)),
                &mut budget,
                &mut byte_budget
            ),
            Err(ReadErr::NeedMore)
        ));

        // 5. Quoted named Tuple fields containing ',', '(', ')' (MEDIUM-22)
        let tuple_type = parse_ch_type(r#"Tuple(`a,b` Int32, "c(d)" String)"#).expect("tuple");
        assert_eq!(
            tuple_type,
            ChType::Tuple(vec![ChType::Int32, ChType::String])
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "regression coverage for wide-schema chunk sizing, initial allocation cap, and top-level cell accounting"
    )]
    fn test_wide_zero_width_schema_bounds_allocation_and_splits_chunks() -> Result<()> {
        // Narrow schemas retain full CHUNK_ROWS batching and pre-allocation
        let narrow_dec = RowBinaryDecoder::new(
            ResultSchema::from_names(["a", "b"]),
            vec![ChType::Int64, ChType::String],
            Vec::new(),
            0,
        );
        assert_eq!(narrow_dec.max_chunk_rows(), CHUNK_ROWS);
        assert_eq!(narrow_dec.initial_chunk_capacity(), CHUNK_ROWS);

        // 1. Wide Tuple() schema: 16,384 Tuple() columns + 1 UInt8 column = 16,385 columns
        let wide_zero_cols = 16_384usize;
        let wide_total_cols = wide_zero_cols + 1;
        let mut wide_col_infos = Vec::with_capacity(wide_total_cols);
        let mut wide_col_types = Vec::with_capacity(wide_total_cols);
        for i in 0..wide_zero_cols {
            wide_col_infos.push(ColumnInfo::with_type(
                format!("t{i}"),
                DataType::Array,
                "Tuple()",
                Some(false),
            ));
            wide_col_types.push(ChType::Tuple(Vec::new()));
        }
        wide_col_infos.push(ColumnInfo::with_type(
            "marker",
            DataType::U8,
            "UInt8",
            Some(false),
        ));
        wide_col_types.push(ChType::UInt8);
        let wide_schema = ResultSchema::new(wide_col_infos);

        // Verify skip_row charges top-level columns against remaining_elements
        let mut pos = 0usize;
        let mut tight_budget = wide_total_cols - 1;
        let mut byte_budget = MAX_CHUNK_BYTES;
        assert!(matches!(
            skip_row(
                &[1u8],
                &mut pos,
                &wide_col_types,
                &mut tight_budget,
                &mut byte_budget
            ),
            Err(ReadErr::ChunkBudgetExceeded(_))
        ));
        pos = 0;
        let mut exact_budget = wide_total_cols;
        byte_budget = MAX_CHUNK_BYTES;
        assert!(
            skip_row(
                &[1u8],
                &mut pos,
                &wide_col_types,
                &mut exact_budget,
                &mut byte_budget
            )
            .is_ok()
        );
        assert_eq!(exact_budget, 0);
        assert_eq!(pos, 1);

        let mut wide_dec =
            RowBinaryDecoder::new(Arc::clone(&wide_schema), wide_col_types, Vec::new(), 0);
        let expected_max_rows = MAX_CHUNK_ELEMENTS / wide_total_cols; // 61
        let expected_init_cap = (MAX_INITIAL_CHUNK_CELLS / wide_total_cols).max(1); // 3
        assert_eq!(wide_dec.max_chunk_rows(), expected_max_rows);
        assert_eq!(wide_dec.initial_chunk_capacity(), expected_init_cap);
        assert!(wide_dec.initial_chunk_capacity() * wide_total_cols <= MAX_INITIAL_CHUNK_CELLS);

        // Feed 5 one-byte rows (below max_chunk_rows): verify remaining_chunk_elements charges
        // all 5 * 16,385 top-level cells.
        wide_dec.push_bytes(&[0u8, 1, 2, 3, 4])?;
        assert!(wide_dec.decode_step()?.is_none());
        assert_eq!(
            wide_dec.remaining_chunk_elements,
            MAX_CHUNK_ELEMENTS - 5 * wide_total_cols
        );

        // Feed 145 more rows (total 150 rows -> chunks of 61, 61, 28)
        let tail_rows: Vec<u8> = (5u8..150u8).collect();
        wide_dec.push_bytes(&tail_rows)?;
        let mut chunks = Vec::new();
        while let Some(chunk) = wide_dec.decode_step()? {
            chunks.push(chunk);
        }
        if let Some(last) = wide_dec.finish_eof()? {
            chunks.push(last);
        }

        let chunk_row_counts: Vec<usize> = chunks.iter().map(ColumnChunk::row_count).collect();
        assert_eq!(chunk_row_counts, vec![61, 61, 28]);
        let mut seen_marker = 0u8;
        for chunk in &chunks {
            assert!(chunk.row_count() * wide_total_cols <= MAX_CHUNK_ELEMENTS);
            for row_idx in 0..chunk.row_count() {
                let row = chunk.row_view(row_idx).expect("expected row");
                assert_eq!(row.get::<Value>(0)?, Value::Array(Vec::new()));
                assert_eq!(row.get::<u8>(wide_total_cols - 1)?, seen_marker);
                seen_marker += 1;
            }
        }
        assert_eq!(seen_marker, 150);

        // 2. Maximum-width FixedString(0) schema (65,535 FixedString(0) + 1 UInt8 = MAX_COLUMNS)
        // with a single 1-byte row: initial capacity must be 1 (65,536 cells, not 67M cells).
        let max_zero_cols = MAX_COLUMNS - 1;
        let mut max_col_infos = Vec::with_capacity(MAX_COLUMNS);
        let mut max_col_types = Vec::with_capacity(MAX_COLUMNS);
        for i in 0..max_zero_cols {
            max_col_infos.push(ColumnInfo::with_type(
                format!("f{i}"),
                DataType::Str,
                "FixedString(0)",
                Some(false),
            ));
            max_col_types.push(ChType::FixedString(0));
        }
        max_col_infos.push(ColumnInfo::with_type(
            "tag",
            DataType::U8,
            "UInt8",
            Some(false),
        ));
        max_col_types.push(ChType::UInt8);
        let mut max_dec = RowBinaryDecoder::new(
            ResultSchema::new(max_col_infos),
            max_col_types,
            vec![42u8],
            0,
        );
        assert_eq!(max_dec.max_chunk_rows(), MAX_CHUNK_ELEMENTS / MAX_COLUMNS);
        assert_eq!(max_dec.initial_chunk_capacity(), 1);
        assert!(max_dec.decode_step()?.is_none());
        assert_eq!(
            max_dec.remaining_chunk_elements,
            MAX_CHUNK_ELEMENTS - MAX_COLUMNS
        );
        let single_chunk = max_dec.finish_eof()?.expect("expected single-row chunk");
        assert_eq!(single_chunk.row_count(), 1);
        let row0 = single_chunk.row_view(0).expect("expected row 0");
        assert_eq!(row0.get::<&str>(0)?, "");
        assert_eq!(row0.get::<u8>(MAX_COLUMNS - 1)?, 42);

        // 3. Wide schema with nested zero-width Tuple(FixedString(0)) columns:
        // 4,096 * Tuple(FixedString(0)) + 1 UInt8 = 4,097 top-level cells + 4,096 inner elements
        // = 8,193 elements/row -> early flush at 122 rows (remaining 454 < 4,097) before
        // max_chunk_rows (244).
        let nested_zero_cols = 4_096usize;
        let nested_total_cols = nested_zero_cols + 1;
        let mut nested_infos = Vec::with_capacity(nested_total_cols);
        let mut nested_types = Vec::with_capacity(nested_total_cols);
        for i in 0..nested_zero_cols {
            nested_infos.push(ColumnInfo::with_type(
                format!("nt{i}"),
                DataType::Array,
                "Tuple(FixedString(0))",
                Some(false),
            ));
            nested_types.push(ChType::Tuple(vec![ChType::FixedString(0)]));
        }
        nested_infos.push(ColumnInfo::with_type(
            "id",
            DataType::U8,
            "UInt8",
            Some(false),
        ));
        nested_types.push(ChType::UInt8);
        let per_row_cost = nested_total_cols + nested_zero_cols; // 8,193
        let expected_early_flush_rows = MAX_CHUNK_ELEMENTS / per_row_cost; // 122
        let mut nested_dec = RowBinaryDecoder::new(
            ResultSchema::new(nested_infos),
            nested_types,
            vec![7u8; expected_early_flush_rows],
            0,
        );
        assert!(expected_early_flush_rows < nested_dec.max_chunk_rows());
        let early_chunk = nested_dec
            .decode_step()?
            .expect("should flush immediately once remaining budget < col_types.len()");
        assert_eq!(early_chunk.row_count(), expected_early_flush_rows);
        assert_eq!(nested_dec.remaining_chunk_elements, MAX_CHUNK_ELEMENTS);
        assert!(nested_dec.finish_eof()?.is_none());

        Ok(())
    }

    #[test]
    fn test_large_string_rows_flush_within_max_chunk_bytes() -> Result<()> {
        let schema = ResultSchema::new(vec![ColumnInfo::with_type(
            "payload",
            DataType::Str,
            "String",
            Some(false),
        )]);
        let mut decoder = RowBinaryDecoder::new(schema, vec![ChType::String], Vec::new(), 0);

        let payload_len: usize = 4 * 1024 * 1024;
        let total_rows: usize = 20;
        let mut row_wire = Vec::with_capacity(payload_len + 8);
        write_varint(&mut row_wire, payload_len as u64);
        let prefix_len = row_wire.len();
        row_wire.resize(prefix_len + payload_len, b'a');
        let row_wire_bytes = row_wire.len();
        let expected_rows_per_chunk = MAX_CHUNK_BYTES / row_wire_bytes;
        assert!(expected_rows_per_chunk > 0 && expected_rows_per_chunk < total_rows);

        let mut chunk_row_counts = Vec::new();
        let mut seen_rows = 0usize;

        for row_idx in 0..total_rows {
            let marker = b'A' + u8::try_from(row_idx % 26)?;
            if let Some(first) = row_wire.get_mut(prefix_len) {
                *first = marker;
            }
            decoder.push_bytes(&row_wire)?;
            while let Some(chunk) = decoder.decode_step()? {
                assert_eq!(decoder.in_progress_bytes, 0);
                assert!(chunk.row_count() * row_wire_bytes <= MAX_CHUNK_BYTES);
                chunk_row_counts.push(chunk.row_count());
                for i in 0..chunk.row_count() {
                    let row = chunk.row_view(i).expect("expected row");
                    let value = row.get::<&str>(0)?;
                    let expected_marker = b'A' + u8::try_from(seen_rows % 26)?;
                    assert_eq!(value.len(), payload_len);
                    assert_eq!(value.as_bytes().first().copied(), Some(expected_marker));
                    seen_rows += 1;
                }
            }
            assert!(decoder.in_progress_bytes <= MAX_CHUNK_BYTES);
        }

        if let Some(last_chunk) = decoder.finish_eof()? {
            assert_eq!(decoder.in_progress_bytes, 0);
            assert!(last_chunk.row_count() * row_wire_bytes <= MAX_CHUNK_BYTES);
            chunk_row_counts.push(last_chunk.row_count());
            for i in 0..last_chunk.row_count() {
                let row = last_chunk.row_view(i).expect("expected row");
                let value = row.get::<&str>(0)?;
                let expected_marker = b'A' + u8::try_from(seen_rows % 26)?;
                assert_eq!(value.len(), payload_len);
                assert_eq!(value.as_bytes().first().copied(), Some(expected_marker));
                seen_rows += 1;
            }
        }

        assert_eq!(seen_rows, total_rows);
        assert_eq!(
            chunk_row_counts,
            vec![
                expected_rows_per_chunk,
                total_rows - expected_rows_per_chunk
            ]
        );
        assert!(chunk_row_counts.len() > 1);
        assert!(chunk_row_counts.iter().all(|&count| count < CHUNK_ROWS));
        assert!(decoder.finish_eof()?.is_none());

        // Single row exactly at MAX_CHUNK_BYTES must decode and flush immediately.
        let fixed_schema = ResultSchema::new(vec![ColumnInfo::with_type(
            "blob",
            DataType::Str,
            format!("FixedString({MAX_CHUNK_BYTES})"),
            Some(false),
        )]);
        let mut fixed_dec = RowBinaryDecoder::new(
            fixed_schema,
            vec![ChType::FixedString(MAX_CHUNK_BYTES)],
            Vec::new(),
            0,
        );
        fixed_dec.push_bytes(&vec![b'z'; MAX_CHUNK_BYTES])?;
        let flushed = fixed_dec
            .decode_step()?
            .expect("single MAX_CHUNK_BYTES row should flush immediately");
        assert_eq!(flushed.row_count(), 1);
        assert_eq!(fixed_dec.in_progress_bytes, 0);
        let row0 = flushed.row_view(0).expect("expected row 0");
        assert_eq!(row0.get::<&str>(0)?.len(), MAX_CHUNK_BYTES);
        drop(flushed);
        assert!(fixed_dec.finish_eof()?.is_none());

        // Verify reset_on_error clears in_progress_bytes as well.
        decoder.push_bytes(&row_wire)?;
        assert!(decoder.decode_step()?.is_none());
        assert_eq!(decoder.in_progress_bytes, row_wire_bytes);
        decoder.reset_on_error();
        assert_eq!(decoder.in_progress_bytes, 0);
        assert!(decoder.in_progress.is_none());

        Ok(())
    }

    #[test]
    fn test_top_level_large_enum_flushes_within_max_chunk_bytes() -> Result<()> {
        // (a) Top-level Enum8 with 2 MiB label across 64 rows (only 64 wire bytes -> 128 MiB
        // decoded) must flush cleanly into chunks strictly bounded by MAX_CHUNK_BYTES.
        let label_len: usize = 2 * 1024 * 1024;
        let large_label = "E".repeat(label_len);
        let enum8_type = ChType::Enum8(vec![(1, large_label), (2, "tiny".to_string())]);
        let schema = ResultSchema::new(vec![ColumnInfo::with_type(
            "status",
            DataType::Str,
            "Enum8",
            Some(false),
        )]);
        let mut decoder = RowBinaryDecoder::new(schema, vec![enum8_type], vec![1u8; 64], 0);

        let expected_rows_per_chunk = MAX_CHUNK_BYTES / label_len; // 32
        let mut chunk_row_counts = Vec::new();
        while let Some(chunk) = decoder.decode_step()? {
            assert_eq!(decoder.in_progress_bytes, 0);
            assert!(chunk.row_count() * label_len <= MAX_CHUNK_BYTES);
            for row_idx in 0..chunk.row_count() {
                let row = chunk.row_view(row_idx).expect("expected row");
                let val = row.get::<&str>(0)?;
                assert_eq!(val.len(), label_len);
                assert_eq!(val.as_bytes().first().copied(), Some(b'E'));
            }
            chunk_row_counts.push(chunk.row_count());
        }
        assert!(decoder.finish_eof()?.is_none());
        assert_eq!(
            chunk_row_counts,
            vec![expected_rows_per_chunk, 64 - expected_rows_per_chunk]
        );

        // Also test Enum16 with a 3 MiB label that does not divide MAX_CHUNK_BYTES evenly,
        // exercising pre-row flush when `in_progress_bytes + row_bytes > MAX_CHUNK_BYTES`.
        let label16_len: usize = 3 * 1024 * 1024;
        let enum16_type = ChType::Enum16(vec![(7, "X".repeat(label16_len))]);
        let schema16 = ResultSchema::new(vec![ColumnInfo::with_type(
            "tag",
            DataType::Str,
            "Enum16",
            Some(false),
        )]);
        let mut wire16 = Vec::with_capacity(25 * 2);
        for _ in 0..25 {
            wire16.extend_from_slice(&7i16.to_le_bytes());
        }
        let mut decoder16 = RowBinaryDecoder::new(schema16, vec![enum16_type], wire16, 0);
        let expected_16_per_chunk = MAX_CHUNK_BYTES / label16_len; // 21 (63 MiB)
        let mut counts16 = Vec::new();
        while let Some(chunk) = decoder16.decode_step()? {
            assert!(chunk.row_count() * label16_len <= MAX_CHUNK_BYTES);
            counts16.push(chunk.row_count());
        }
        if let Some(last) = decoder16.finish_eof()? {
            assert!(last.row_count() * label16_len <= MAX_CHUNK_BYTES);
            counts16.push(last.row_count());
        }
        assert_eq!(
            counts16,
            vec![expected_16_per_chunk, 25 - expected_16_per_chunk]
        );

        Ok(())
    }

    #[test]
    fn test_nested_array_enum_amplification_rejected_without_oom() -> Result<()> {
        // (b) Single row of Array(Enum8) with 1 MiB label repeated 100 times (~100 wire bytes ->
        // 100 MiB decoded > MAX_CHUNK_BYTES) must fail immediately with ErrorKind::Decode.
        let label_len: usize = 1024 * 1024;
        let enum8_type = ChType::Enum8(vec![(1, "A".repeat(label_len)), (2, "ok".to_string())]);
        let array_enum_type = ChType::Array(Box::new(enum8_type));

        let mut bomb_wire = Vec::with_capacity(104);
        write_varint(&mut bomb_wire, 100);
        bomb_wire.resize(bomb_wire.len() + 100, 1u8);

        let schema = ResultSchema::new(vec![ColumnInfo::with_type(
            "items",
            DataType::Array,
            "Array(Enum8)",
            Some(false),
        )]);
        let mut decoder = RowBinaryDecoder::new(
            Arc::clone(&schema),
            vec![array_enum_type.clone()],
            bomb_wire,
            0,
        );
        let err = decoder
            .decode_step()
            .expect_err("oversized Array(Enum8) row must be rejected");
        assert!(matches!(err.kind(), rsql_driver::ErrorKind::Decode(_)));

        // Small elements using the short label (variant 2 = "ok") must still decode cleanly
        // even when the same Enum8 defines a 1 MiB variant.
        let mut ok_wire = Vec::with_capacity(104);
        write_varint(&mut ok_wire, 100);
        ok_wire.resize(ok_wire.len() + 100, 2u8);
        let mut ok_decoder = RowBinaryDecoder::new(schema, vec![array_enum_type], ok_wire, 0);
        let chunk = ok_decoder
            .finish_eof()?
            .expect("small-label Array(Enum8) row should decode");
        assert_eq!(chunk.row_count(), 1);
        let val = chunk.row_view(0).expect("row 0").get::<Value>(0)?;
        assert!(matches!(&val, Value::Array(items) if items.len() == 100));

        // Map(Enum16, Enum16) single-row amplification also rejected cleanly without OOM.
        let enum16_type = ChType::Enum16(vec![(1, "B".repeat(label_len))]);
        let map_enum_type = ChType::Map(Box::new(enum16_type.clone()), Box::new(enum16_type));
        let mut map_bomb = Vec::new();
        write_varint(&mut map_bomb, 40);
        for _ in 0..80 {
            map_bomb.extend_from_slice(&1i16.to_le_bytes());
        }
        let map_schema = ResultSchema::new(vec![ColumnInfo::with_type(
            "m",
            DataType::Map,
            "Map(Enum16, Enum16)",
            Some(false),
        )]);
        let mut map_decoder = RowBinaryDecoder::new(map_schema, vec![map_enum_type], map_bomb, 0);
        let map_err = map_decoder
            .decode_step()
            .expect_err("oversized Map(Enum16, Enum16) row must be rejected");
        assert!(matches!(map_err.kind(), rsql_driver::ErrorKind::Decode(_)));

        Ok(())
    }
}
