//! High-throughput buffered JSON serialization helpers shared by `json`, `jsonl`, and `columnar`.

use crate::error::Result;
#[cfg(any(feature = "json", feature = "jsonl"))]
use crate::truncate::deduplicate_column_names;
use crate::truncate::{TruncatedValueRef, truncate_str};
use rsql_drivers::{
    BoolColumn, BytesColumn, ColumnData, Error as DriverError, StrColumn, ValueRef, format_date,
    format_datetime, format_decimal, format_time, write_base64,
};
use std::fmt::Write as _;
use std::io::Write;

/// Initial capacity for batched JSON output buffers (64 KiB).
pub(crate) const JSON_BUF_CAPACITY: usize = 64 * 1024;
/// Flush buffered bytes to the underlying `Write` sink once this threshold is reached.
pub(crate) const JSON_FLUSH_THRESHOLD: usize = 60 * 1024;

/// Flushes `buf` into `writer` whenever `buf.len() >= JSON_FLUSH_THRESHOLD`.
#[inline]
pub(crate) fn maybe_flush<W: Write>(buf: &mut Vec<u8>, writer: &mut W) -> Result<()> {
    if buf.len() >= JSON_FLUSH_THRESHOLD {
        writer.write_all(buf)?;
        buf.clear();
    }
    Ok(())
}

/// Appends a valid RFC 8259 JSON-escaped quoted string into `buf`.
pub(crate) fn push_json_str(buf: &mut Vec<u8>, s: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";

    buf.push(b'"');
    let bytes = s.as_bytes();
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: &[u8] = match b {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            0x08 => b"\\b",
            0x0C => b"\\f",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0x00..=0x1F => {
                buf.extend_from_slice(bytes.get(start..i).unwrap_or_default());
                let hi = HEX.get(usize::from(b >> 4)).copied().unwrap_or(b'0');
                let lo = HEX.get(usize::from(b & 0x0F)).copied().unwrap_or(b'0');
                buf.extend_from_slice(&[b'\\', b'u', b'0', b'0', hi, lo]);
                start = i + 1;
                continue;
            }
            _ => continue,
        };
        buf.extend_from_slice(bytes.get(start..i).unwrap_or_default());
        buf.extend_from_slice(esc);
        start = i + 1;
    }
    buf.extend_from_slice(bytes.get(start..).unwrap_or_default());
    buf.push(b'"');
}

/// Pre-escapes object key prefixes (`"col":` or `,"col":` for compact, `    "col": ` or
/// `,\n    "col": ` for pretty array elements) once per query, deterministically deduplicating
/// duplicate column names.
#[cfg(any(feature = "json", feature = "jsonl"))]
pub(crate) fn precompute_key_prefixes<'a>(
    column_names: impl IntoIterator<Item = &'a str>,
    pretty: bool,
) -> Vec<Vec<u8>> {
    deduplicate_column_names(column_names)
        .into_iter()
        .enumerate()
        .map(|(idx, name)| {
            let mut prefix = Vec::with_capacity(name.len() + 12);
            if pretty {
                if idx > 0 {
                    prefix.extend_from_slice(b",\n");
                }
                prefix.extend_from_slice(b"    ");
                push_json_str(&mut prefix, &name);
                prefix.extend_from_slice(b": ");
            } else {
                if idx > 0 {
                    prefix.push(b',');
                }
                push_json_str(&mut prefix, &name);
                prefix.push(b':');
            }
            prefix
        })
        .collect()
}

#[inline]
fn push_int<T: itoa::Integer>(buf: &mut Vec<u8>, value: T) {
    let mut ibuf = itoa::Buffer::new();
    buf.extend_from_slice(ibuf.format(value).as_bytes());
}

#[inline]
fn push_quoted_int<T: itoa::Integer>(buf: &mut Vec<u8>, value: T) {
    let mut ibuf = itoa::Buffer::new();
    buf.push(b'"');
    buf.extend_from_slice(ibuf.format(value).as_bytes());
    buf.push(b'"');
}

#[inline]
fn push_f32(buf: &mut Vec<u8>, value: f32) {
    if value.is_finite() {
        let mut rbuf = ryu::Buffer::new();
        buf.extend_from_slice(rbuf.format_finite(value).as_bytes());
    } else {
        buf.extend_from_slice(b"null");
    }
}

#[inline]
fn push_f64(buf: &mut Vec<u8>, value: f64) {
    if value.is_finite() {
        let mut rbuf = ryu::Buffer::new();
        buf.extend_from_slice(rbuf.format_finite(value).as_bytes());
    } else {
        buf.extend_from_slice(b"null");
    }
}

#[inline]
fn push_truncated_str(buf: &mut Vec<u8>, text: &str, max_cell_bytes: usize) {
    if max_cell_bytes == 0 || text.len() <= max_cell_bytes {
        push_json_str(buf, text);
    } else {
        let truncated = truncate_str(text, max_cell_bytes);
        push_json_str(buf, truncated.as_ref());
    }
}

fn push_base64_json(buf: &mut Vec<u8>, bytes: &[u8], max_cell_bytes: usize) {
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    write_base64(bytes, &mut encoded).unwrap_or_default();
    if max_cell_bytes == 0 || encoded.len() <= max_cell_bytes {
        // Standard base64 alphabet contains only A-Z, a-z, 0-9, +, /, = (no JSON escaping needed).
        buf.push(b'"');
        buf.extend_from_slice(encoded.as_bytes());
        buf.push(b'"');
    } else {
        let truncated = truncate_str(&encoded, max_cell_bytes);
        push_json_str(buf, truncated.as_ref());
    }
}

const MAX_RAW_JSON_DEPTH: usize = 128;

struct RawJsonFormatter<'a> {
    bytes: &'a [u8],
    pos: usize,
    out: Vec<u8>,
    pretty_indent: Option<&'a [u8]>,
}

impl<'a> RawJsonFormatter<'a> {
    fn new(raw: &'a str, pretty_indent: Option<&'a [u8]>) -> Self {
        Self {
            bytes: raw.as_bytes(),
            pos: 0,
            out: Vec::with_capacity(raw.len()),
            pretty_indent,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn push_newline_indent(&mut self, level: usize) {
        if let Some(base) = self.pretty_indent {
            self.out.push(b'\n');
            self.out.extend_from_slice(base);
            for _ in 0..level {
                self.out.extend_from_slice(b"  ");
            }
        }
    }

    fn parse_string(&mut self) -> bool {
        if self.bytes.get(self.pos) != Some(&b'"') {
            return false;
        }
        let start = self.pos;
        self.pos += 1;
        while let Some(&b) = self.bytes.get(self.pos) {
            match b {
                b'"' => {
                    self.pos += 1;
                    if let Some(slice) = self.bytes.get(start..self.pos) {
                        self.out.extend_from_slice(slice);
                        return true;
                    }
                    return false;
                }
                b'\\' => {
                    self.pos += 1;
                    match self.bytes.get(self.pos) {
                        Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {
                            self.pos += 1;
                        }
                        Some(&b'u') => {
                            self.pos += 1;
                            let hex = self.bytes.get(self.pos..self.pos + 4);
                            if !hex.is_some_and(|h| h.iter().all(u8::is_ascii_hexdigit)) {
                                return false;
                            }
                            self.pos += 4;
                        }
                        _ => return false,
                    }
                }
                0x00..=0x1F => return false,
                _ => self.pos += 1,
            }
        }
        false
    }

    fn parse_number(&mut self) -> bool {
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        match self.bytes.get(self.pos) {
            Some(&b'0') => self.pos += 1,
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                    self.pos += 1;
                }
            }
            _ => return false,
        }
        if self.bytes.get(self.pos) == Some(&b'.') {
            self.pos += 1;
            if !self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                return false;
            }
            while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
        }
        if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                return false;
            }
            while self.bytes.get(self.pos).is_some_and(u8::is_ascii_digit) {
                self.pos += 1;
            }
        }
        if let Some(slice) = self.bytes.get(start..self.pos) {
            self.out.extend_from_slice(slice);
            true
        } else {
            false
        }
    }

    fn parse_array(&mut self, depth: usize) -> bool {
        self.pos += 1;
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b']') {
            self.pos += 1;
            self.out.extend_from_slice(b"[]");
            return true;
        }
        self.out.push(b'[');
        self.push_newline_indent(depth + 1);
        loop {
            if !self.parse_value(depth + 1) {
                return false;
            }
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => {
                    self.pos += 1;
                    self.out.push(b',');
                    self.push_newline_indent(depth + 1);
                    self.skip_ws();
                }
                Some(&b']') => {
                    self.pos += 1;
                    self.push_newline_indent(depth);
                    self.out.push(b']');
                    return true;
                }
                _ => return false,
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> bool {
        self.pos += 1;
        self.skip_ws();
        if self.bytes.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            self.out.extend_from_slice(b"{}");
            return true;
        }
        self.out.push(b'{');
        self.push_newline_indent(depth + 1);
        loop {
            if !self.parse_string() {
                return false;
            }
            self.skip_ws();
            if self.bytes.get(self.pos) != Some(&b':') {
                return false;
            }
            self.pos += 1;
            self.out.push(b':');
            if self.pretty_indent.is_some() {
                self.out.push(b' ');
            }
            self.skip_ws();
            if !self.parse_value(depth + 1) {
                return false;
            }
            self.skip_ws();
            match self.bytes.get(self.pos) {
                Some(&b',') => {
                    self.pos += 1;
                    self.out.push(b',');
                    self.push_newline_indent(depth + 1);
                    self.skip_ws();
                }
                Some(&b'}') => {
                    self.pos += 1;
                    self.push_newline_indent(depth);
                    self.out.push(b'}');
                    return true;
                }
                _ => return false,
            }
        }
    }

    fn parse_value(&mut self, depth: usize) -> bool {
        if depth > MAX_RAW_JSON_DEPTH {
            return false;
        }
        self.skip_ws();
        match self.bytes.get(self.pos) {
            Some(&b'"') => self.parse_string(),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(&b'[') => self.parse_array(depth),
            Some(&b'{') => self.parse_object(depth),
            Some(&b't') if self.bytes.get(self.pos..self.pos + 4) == Some(b"true") => {
                self.pos += 4;
                self.out.extend_from_slice(b"true");
                true
            }
            Some(&b'f') if self.bytes.get(self.pos..self.pos + 5) == Some(b"false") => {
                self.pos += 5;
                self.out.extend_from_slice(b"false");
                true
            }
            Some(&b'n') if self.bytes.get(self.pos..self.pos + 4) == Some(b"null") => {
                self.pos += 4;
                self.out.extend_from_slice(b"null");
                true
            }
            _ => false,
        }
    }
}

/// Validates RFC 8259 JSON and formats it compactly or pretty-printed while preserving all JSON
/// number tokens byte-for-byte (no `f64` rounding on >64-bit integers or exponents like `1e400`).
fn format_raw_json(raw: &str, pretty_indent: Option<&[u8]>) -> Option<Vec<u8>> {
    let mut parser = RawJsonFormatter::new(raw, pretty_indent);
    if !parser.parse_value(0) {
        return None;
    }
    parser.skip_ws();
    (parser.pos == parser.bytes.len()).then_some(parser.out)
}

fn push_nested_json(
    buf: &mut Vec<u8>,
    value: ValueRef<'_>,
    max_cell_bytes: usize,
    pretty_indent: Option<&[u8]>,
) -> Result<()> {
    let wrapped = TruncatedValueRef::new(value, max_cell_bytes);
    if max_cell_bytes > 0 {
        let mut compact = Vec::with_capacity(128);
        serde_json::to_writer(&mut compact, &wrapped)?;
        if compact.len() > max_cell_bytes {
            let text =
                std::str::from_utf8(&compact).map_err(|e| crate::Error::IoError(e.to_string()))?;
            push_truncated_str(buf, text, max_cell_bytes);
            return Ok(());
        }
        if pretty_indent.is_none() {
            buf.extend_from_slice(&compact);
            return Ok(());
        }
    }
    if let Some(indent) = pretty_indent {
        let mut nested = Vec::with_capacity(128);
        serde_json::to_writer_pretty(&mut nested, &wrapped)?;
        for (line_idx, line) in nested.split(|&b| b == b'\n').enumerate() {
            if line_idx > 0 {
                buf.push(b'\n');
                buf.extend_from_slice(indent);
            }
            buf.extend_from_slice(line);
        }
    } else {
        serde_json::to_writer(&mut *buf, &wrapped)?;
    }
    Ok(())
}

fn push_raw_json_value(
    buf: &mut Vec<u8>,
    raw: &str,
    max_cell_bytes: usize,
    pretty_indent: Option<&[u8]>,
) {
    let Some(compact) = format_raw_json(raw, None) else {
        push_truncated_str(buf, raw, max_cell_bytes);
        return;
    };
    if max_cell_bytes > 0 && compact.len() > max_cell_bytes {
        if let Ok(text) = std::str::from_utf8(&compact) {
            push_truncated_str(buf, text, max_cell_bytes);
        } else {
            push_truncated_str(buf, raw, max_cell_bytes);
        }
        return;
    }
    if let Some(indent) = pretty_indent
        && let Some(pretty) = format_raw_json(raw, Some(indent))
    {
        buf.extend_from_slice(&pretty);
    } else {
        buf.extend_from_slice(&compact);
    }
}

/// Writes a [`ValueRef`] as compact or pretty JSON directly into `buf`.
pub(crate) fn write_json_value_ref(
    buf: &mut Vec<u8>,
    value: ValueRef<'_>,
    max_cell_bytes: usize,
    pretty_indent: Option<&[u8]>,
) -> Result<()> {
    match value {
        ValueRef::Null => buf.extend_from_slice(b"null"),
        ValueRef::Bool(v) => buf.extend_from_slice(if v { b"true" } else { b"false" }),
        ValueRef::Bytes(bytes) => push_base64_json(buf, bytes, max_cell_bytes),
        ValueRef::I8(v) => push_int(buf, v),
        ValueRef::I16(v) => push_int(buf, v),
        ValueRef::I32(v) => push_int(buf, v),
        ValueRef::I64(v) => push_int(buf, v),
        ValueRef::I128(v) => push_quoted_int(buf, v),
        ValueRef::U8(v) => push_int(buf, v),
        ValueRef::U16(v) => push_int(buf, v),
        ValueRef::U32(v) => push_int(buf, v),
        ValueRef::U64(v) => push_int(buf, v),
        ValueRef::U128(v) => push_quoted_int(buf, v),
        ValueRef::F32(v) => push_f32(buf, v),
        ValueRef::F64(v) => push_f64(buf, v),
        ValueRef::Str(text) => push_truncated_str(buf, text, max_cell_bytes),
        ValueRef::Json(raw) => push_raw_json_value(buf, raw, max_cell_bytes, pretty_indent),
        ValueRef::Decimal(v) => {
            let mut dbuf = [0u8; 40];
            buf.push(b'"');
            buf.extend_from_slice(format_decimal(v, &mut dbuf).as_bytes());
            buf.push(b'"');
        }
        ValueRef::Date(v) => {
            let mut dbuf = [0u8; 10];
            buf.push(b'"');
            if let Some(s) = format_date(v, &mut dbuf) {
                buf.extend_from_slice(s.as_bytes());
            } else {
                let mut fallback = String::new();
                write!(&mut fallback, "{v}").unwrap_or_default();
                buf.extend_from_slice(fallback.as_bytes());
            }
            buf.push(b'"');
        }
        ValueRef::Time(v) => {
            let mut tbuf = [0u8; 18];
            buf.push(b'"');
            buf.extend_from_slice(format_time(v, &mut tbuf).as_bytes());
            buf.push(b'"');
        }
        ValueRef::DateTime(v) => {
            let mut dtbuf = [0u8; 32];
            buf.push(b'"');
            if let Some(s) = format_datetime(v, &mut dtbuf) {
                buf.extend_from_slice(s.as_bytes());
            } else {
                let mut fallback = String::new();
                write!(&mut fallback, "{v}").unwrap_or_default();
                buf.extend_from_slice(fallback.as_bytes());
            }
            buf.push(b'"');
        }
        ValueRef::Timestamp(v) => {
            buf.push(b'"');
            let mut formatted = String::new();
            write!(&mut formatted, "{v}").unwrap_or_default();
            buf.extend_from_slice(formatted.as_bytes());
            buf.push(b'"');
        }
        ValueRef::Uuid(v) => {
            let mut ubuf = [0u8; 36];
            buf.push(b'"');
            buf.extend_from_slice(v.hyphenated().encode_lower(&mut ubuf).as_bytes());
            buf.push(b'"');
        }
        ValueRef::Array(_) | ValueRef::Map(_) => {
            push_nested_json(buf, value, max_cell_bytes, pretty_indent)?;
        }
    }
    Ok(())
}

#[cold]
#[inline(never)]
fn cell_oob(row: usize) -> crate::Error {
    DriverError::decode(format!("row index {row} out of bounds")).into()
}

/// Fast columnar cell serializer writing directly from a [`ColumnData`] slice into `buf`,
/// avoiding per-cell `ValueRef` construction on primitive, string, and binary columns.
#[inline]
pub(crate) fn write_json_column_cell(
    buf: &mut Vec<u8>,
    col: &ColumnData<'_>,
    row: usize,
    max_cell_bytes: usize,
    pretty_indent: Option<&[u8]>,
) -> Result<()> {
    match col {
        ColumnData::Null { len } => {
            if row >= *len {
                return Err(cell_oob(row));
            }
            buf.extend_from_slice(b"null");
        }
        ColumnData::I64 { values, nulls } => {
            let &v = values.get(row).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                buf.extend_from_slice(b"null");
            } else {
                push_int(buf, v);
            }
        }
        ColumnData::I32 { values, nulls } => {
            let &v = values.get(row).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                buf.extend_from_slice(b"null");
            } else {
                push_int(buf, v);
            }
        }
        ColumnData::F64 { values, nulls } => {
            let &v = values.get(row).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                buf.extend_from_slice(b"null");
            } else {
                push_f64(buf, v);
            }
        }
        ColumnData::F32 { values, nulls } => {
            let &v = values.get(row).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                buf.extend_from_slice(b"null");
            } else {
                push_f32(buf, v);
            }
        }
        ColumnData::Bool(BoolColumn::Slice { values, nulls }) => {
            let &v = values.get(row).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                buf.extend_from_slice(b"null");
            } else {
                buf.extend_from_slice(if v { b"true" } else { b"false" });
            }
        }
        ColumnData::Str(StrColumn::Packed {
            offsets,
            data,
            nulls,
        }) => {
            let &start = offsets.get(row).ok_or_else(|| cell_oob(row))?;
            let &end = offsets.get(row + 1).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                buf.extend_from_slice(b"null");
            } else {
                let text = data.get(start..end).ok_or_else(|| cell_oob(row))?;
                push_truncated_str(buf, text, max_cell_bytes);
            }
        }
        ColumnData::Str(col) => match col.try_get(row)? {
            Some(text) => push_truncated_str(buf, text, max_cell_bytes),
            None => buf.extend_from_slice(b"null"),
        },
        ColumnData::Bytes(BytesColumn::Packed {
            offsets,
            data,
            nulls,
        }) => {
            let &start = offsets.get(row).ok_or_else(|| cell_oob(row))?;
            let &end = offsets.get(row + 1).ok_or_else(|| cell_oob(row))?;
            if nulls.is_some_and(|n| n.is_null(row)) {
                buf.extend_from_slice(b"null");
            } else {
                let bytes = data.get(start..end).ok_or_else(|| cell_oob(row))?;
                push_base64_json(buf, bytes, max_cell_bytes);
            }
        }
        ColumnData::Bytes(col) => match col.try_get(row)? {
            Some(bytes) => push_base64_json(buf, bytes, max_cell_bytes),
            None => buf.extend_from_slice(b"null"),
        },
        other => {
            let val = other.get_value_ref(row)?;
            write_json_value_ref(buf, val, max_cell_bytes, pretty_indent)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use jiff::Timestamp;
    use jiff::civil::{Date, DateTime, Time};
    use rsql_drivers::{NullBuffer, Value};
    use serde_json::json;

    #[test]
    fn test_maybe_flush_and_json_string_escaping() -> Result<()> {
        let mut out = Vec::new();
        let mut buf = vec![b'a'; 16];
        maybe_flush(&mut buf, &mut out)?;
        assert_eq!(out, [] as [u8; 0]);
        assert_eq!(buf.len(), 16);

        buf.resize(JSON_FLUSH_THRESHOLD, b'x');
        maybe_flush(&mut buf, &mut out)?;
        assert_eq!(out.len(), JSON_FLUSH_THRESHOLD);
        assert_eq!(buf, [] as [u8; 0]);

        let mut escaped = Vec::new();
        push_json_str(&mut escaped, "a\"b\\c\x08d\x0ce\nf\rg\th\x00\x1fi");
        assert_eq!(
            String::from_utf8(escaped)?,
            "\"a\\\"b\\\\c\\bd\\fe\\nf\\rg\\th\\u0000\\u001fi\""
        );
        Ok(())
    }

    #[test]
    fn test_write_json_value_ref_all_variants()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let ts: Timestamp = "2025-06-15T10:20:30Z".parse()?;
        let neg_date = Date::constant(-44, 3, 15);
        let neg_dt = DateTime::constant(-44, 3, 15, 10, 20, 30, 0);
        let arr = vec![Value::I64(1), Value::String("ab".to_string())];
        let map = Value::from(json!({"k": "val"}));

        let cases: Vec<(ValueRef<'_>, usize, Option<&[u8]>, &str)> = vec![
            (ValueRef::Null, 0, None, "null"),
            (ValueRef::Bool(true), 0, None, "true"),
            (ValueRef::Bool(false), 0, None, "false"),
            (
                ValueRef::Bytes(b"hello world"),
                0,
                None,
                "\"aGVsbG8gd29ybGQ=\"",
            ),
            (
                ValueRef::Bytes(b"hello world"),
                4,
                None,
                "\"aGVs... [truncated 12 bytes]\"",
            ),
            (ValueRef::Decimal("12.340".parse()?), 0, None, r#""12.340""#),
            (
                ValueRef::Uuid("12345678-1234-5678-9012-123456789012".parse()?),
                0,
                None,
                r#""12345678-1234-5678-9012-123456789012""#,
            ),
            (ValueRef::I8(-1), 0, None, "-1"),
            (ValueRef::I16(-2), 0, None, "-2"),
            (ValueRef::I32(-3), 0, None, "-3"),
            (ValueRef::I64(-4), 0, None, "-4"),
            (ValueRef::I128(-5), 0, None, "\"-5\""),
            (ValueRef::U8(1), 0, None, "1"),
            (ValueRef::U16(2), 0, None, "2"),
            (ValueRef::U32(3), 0, None, "3"),
            (ValueRef::U64(4), 0, None, "4"),
            (ValueRef::U128(5), 0, None, "\"5\""),
            (ValueRef::F32(1.5), 0, None, "1.5"),
            (ValueRef::F32(f32::NAN), 0, None, "null"),
            (ValueRef::F32(f32::INFINITY), 0, None, "null"),
            (ValueRef::F64(2.5), 0, None, "2.5"),
            (ValueRef::F64(f64::NAN), 0, None, "null"),
            (ValueRef::F64(f64::NEG_INFINITY), 0, None, "null"),
            (ValueRef::Str("abcdef"), 0, None, "\"abcdef\""),
            (
                ValueRef::Str("abcdef"),
                3,
                None,
                "\"abc... [truncated 3 bytes]\"",
            ),
            (ValueRef::Json(" {\"a\":1} "), 0, None, "{\"a\":1}"),
            (ValueRef::Json("{\n\"a\":1\n}"), 0, None, "{\"a\":1}"),
            (
                ValueRef::Date(Date::constant(2025, 1, 2)),
                0,
                None,
                "\"2025-01-02\"",
            ),
            (ValueRef::Date(neg_date), 0, None, "\"-000044-03-15\""),
            (
                ValueRef::Time(Time::constant(12, 34, 56, 0)),
                0,
                None,
                "\"12:34:56\"",
            ),
            (
                ValueRef::DateTime(DateTime::constant(2025, 1, 2, 3, 4, 5, 0)),
                0,
                None,
                "\"2025-01-02T03:04:05\"",
            ),
            (
                ValueRef::DateTime(neg_dt),
                0,
                None,
                "\"-000044-03-15T10:20:30\"",
            ),
            (ValueRef::Timestamp(ts), 0, None, "\"2025-06-15T10:20:30Z\""),
            (ValueRef::Array(&arr), 0, None, "[1,\"ab\"]"),
            (map.as_ref(), 0, None, "{\"k\":\"val\"}"),
        ];

        for (val, max_bytes, indent, expected) in cases {
            let mut buf = Vec::new();
            write_json_value_ref(&mut buf, val, max_bytes, indent)?;
            assert_eq!(String::from_utf8(buf)?, expected, "val={val:?}");
        }

        // Pretty-printed nested JSON and array with indentation
        let mut pretty_buf = Vec::new();
        write_json_value_ref(
            &mut pretty_buf,
            ValueRef::Json(r#"{"a":1}"#),
            0,
            Some(b"    "),
        )?;
        assert_eq!(String::from_utf8(pretty_buf)?, "{\n      \"a\": 1\n    }");

        let mut pretty_arr = Vec::new();
        write_json_value_ref(&mut pretty_arr, ValueRef::Array(&arr), 0, Some(b"  "))?;
        assert!(String::from_utf8(pretty_arr)?.contains("\n  "));

        Ok(())
    }

    fn render_json_cell(col: &ColumnData<'_>, row: usize) -> Result<String> {
        let mut buf = Vec::new();
        write_json_column_cell(&mut buf, col, row, 0, None)?;
        Ok(String::from_utf8(buf).unwrap_or_default())
    }

    #[test]
    fn test_write_json_column_cell_primitives_and_bounds() -> Result<()> {
        let nulls = NullBuffer::Bools(&[true, false]);

        let null_col = ColumnData::Null { len: 1 };
        assert_eq!(render_json_cell(&null_col, 0)?, "null");
        assert!(render_json_cell(&null_col, 1).is_err());

        let prim_cols: Vec<(ColumnData<'_>, &str)> = vec![
            (
                ColumnData::I64 {
                    values: &[10, 20],
                    nulls: Some(nulls),
                },
                "10",
            ),
            (
                ColumnData::I32 {
                    values: &[3, 4],
                    nulls: Some(nulls),
                },
                "3",
            ),
            (
                ColumnData::F64 {
                    values: &[1.25, 2.5],
                    nulls: Some(nulls),
                },
                "1.25",
            ),
            (
                ColumnData::F32 {
                    values: &[0.5, 1.5],
                    nulls: Some(nulls),
                },
                "0.5",
            ),
            (
                ColumnData::Bool(BoolColumn::Slice {
                    values: &[true, false],
                    nulls: Some(nulls),
                }),
                "true",
            ),
        ];

        for (col, expected_first) in prim_cols {
            assert_eq!(render_json_cell(&col, 0)?, expected_first);
            assert_eq!(render_json_cell(&col, 1)?, "null");
            assert!(render_json_cell(&col, 2).is_err());
        }

        let bool_false = ColumnData::Bool(BoolColumn::Slice {
            values: &[false],
            nulls: None,
        });
        assert_eq!(render_json_cell(&bool_false, 0)?, "false");
        Ok(())
    }

    #[test]
    fn test_write_json_column_cell_str_bytes_and_fallback() -> Result<()> {
        let nulls = NullBuffer::Bools(&[true, false]);

        let packed_str = ColumnData::Str(StrColumn::Packed {
            offsets: &[0, 2, 2],
            data: "hi",
            nulls: Some(nulls),
        });
        assert_eq!(render_json_cell(&packed_str, 0)?, "\"hi\"");
        assert_eq!(render_json_cell(&packed_str, 1)?, "null");
        assert!(render_json_cell(&packed_str, 2).is_err());

        let off_str = ColumnData::Str(StrColumn::Offsets32 {
            offsets: &[0, 2, 2],
            data: b"ok",
            nulls: Some(nulls),
        });
        assert_eq!(render_json_cell(&off_str, 0)?, "\"ok\"");
        assert_eq!(render_json_cell(&off_str, 1)?, "null");

        let packed_bytes = ColumnData::Bytes(BytesColumn::Packed {
            offsets: &[0, 2, 2],
            data: b"ab",
            nulls: Some(nulls),
        });
        assert_eq!(render_json_cell(&packed_bytes, 0)?, "\"YWI=\"");
        assert_eq!(render_json_cell(&packed_bytes, 1)?, "null");
        assert!(render_json_cell(&packed_bytes, 2).is_err());

        let off_bytes = ColumnData::Bytes(BytesColumn::Offsets32 {
            offsets: &[0, 2, 2],
            data: b"ab",
            nulls: Some(nulls),
        });
        assert_eq!(render_json_cell(&off_bytes, 0)?, "\"YWI=\"");
        assert_eq!(render_json_cell(&off_bytes, 1)?, "null");

        let fallback = ColumnData::U16 {
            values: &[7],
            nulls: None,
        };
        assert_eq!(render_json_cell(&fallback, 0)?, "7");
        Ok(())
    }

    #[test]
    fn test_raw_json_precision_truncation_and_non_string_map_keys()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        // >64-bit integer and 1e400 preserved verbatim with max_cell_bytes > 0 & pretty indent
        let raw = r#"{"big": 123456789012345678901234567890, "huge": 1e400}"#;
        let mut buf = Vec::new();
        write_json_value_ref(&mut buf, ValueRef::Json(raw), 4096, None)?;
        assert_eq!(
            String::from_utf8(buf)?,
            r#"{"big":123456789012345678901234567890,"huge":1e400}"#
        );

        let mut pretty_buf = Vec::new();
        write_json_value_ref(&mut pretty_buf, ValueRef::Json(raw), 4096, Some(b"  "))?;
        let pretty = String::from_utf8(pretty_buf)?;
        assert!(
            pretty.contains("123456789012345678901234567890"),
            "{pretty}"
        );
        assert!(pretty.contains("1e400"), "{pretty}");

        // Huge numeric JSON array is capped by max_cell_bytes
        let huge_arr = format!("[{}]", vec!["12345"; 200].join(","));
        let mut trunc_buf = Vec::new();
        write_json_value_ref(&mut trunc_buf, ValueRef::Json(&huge_arr), 32, None)?;
        let trunc_str = String::from_utf8(trunc_buf)?;
        let parsed: serde_json::Value = serde_json::from_str(&trunc_str)?;
        assert!(parsed.as_str().is_some_and(|s| s.contains("truncated")));

        // Map with Null, NaN, float, and Array keys serializes cleanly to valid JSON
        let exotic_map = Value::map(
            [
                (Value::Null, Value::I64(1)),
                (Value::F64(f64::NAN), Value::I64(2)),
                (Value::F64(1.5), Value::I64(3)),
                (Value::Array(vec![Value::I64(9)]), Value::I64(4)),
            ]
            .into_iter()
            .collect(),
        );
        let mut map_buf = Vec::new();
        write_json_value_ref(&mut map_buf, exotic_map.as_ref(), 0, None)?;
        let map_json: serde_json::Value = serde_json::from_slice(&map_buf)?;
        assert_eq!(map_json["null"], json!(1));
        assert_eq!(map_json["NaN"], json!(2));
        assert_eq!(map_json["1.5"], json!(3));
        Ok(())
    }
}
