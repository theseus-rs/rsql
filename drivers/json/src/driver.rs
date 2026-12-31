use file_type::FileType;
use polars::io::SerReader;
use polars::prelude::{IntoLazy, JsonReader};
use polars_sql::SQLContext;
use rsql_driver::{
    Error, Result, TypedDriver, UrlExtension, open_regular_file, parse_bounded_byte_limit,
};
use rsql_driver_polars::Connection;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::num::NonZeroUsize;
use std::path::Path;
use url::Url;

const DEFAULT_MAX_JSON_BYTES: u64 = 256 * 1024 * 1024;
const MAX_JSON_ROWS: usize = 5_000_000;
const MAX_JSON_COLUMNS: usize = 4_096;
const MAX_JSON_CELLS: usize = 5_000_000;
const MAX_JSON_DEPTH: usize = 128;
const UTF8_BOM: &[u8; 3] = b"\xef\xbb\xbf";

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "json"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let query_parameters: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();

        // Read Options
        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
        let ignore_errors = query_parameters
            .get("ignore_errors")
            .is_some_and(|value| value == "true");
        if ignore_errors {
            return Err(Error::invalid_url(
                "ignore_errors=true is not supported by the json driver; use jsonl for NDJSON files",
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
        let max_bytes = parse_bounded_byte_limit(
            &parsed_url,
            "max_decompressed_bytes",
            DEFAULT_MAX_JSON_BYTES,
            DEFAULT_MAX_JSON_BYTES,
        )?;

        #[cfg(not(target_family = "wasm"))]
        let data_frame = tokio::task::spawn_blocking(move || {
            read_json(&file_name, infer_schema_length, ignore_errors, max_bytes)
        })
        .await
        .map_err(|error| Error::io(error.to_string()))??;
        #[cfg(target_family = "wasm")]
        let data_frame = read_json(&file_name, infer_schema_length, ignore_errors, max_bytes)?;

        let context = SQLContext::new();
        context.register(table_name.as_str(), data_frame.lazy());

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type.media_types().contains(&"application/json")
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
struct KeyDigest {
    fnv1a: u64,
    mix: u64,
    len: usize,
}

impl KeyDigest {
    const fn new() -> Self {
        Self {
            fnv1a: 0xcbf2_9ce4_8422_2325,
            mix: 0x9e37_79b9_7f4a_7c15,
            len: 0,
        }
    }

    fn push(&mut self, byte: u8) {
        self.fnv1a ^= u64::from(byte);
        self.fnv1a = self.fnv1a.wrapping_mul(0x0100_0000_01b3);
        self.mix = self.mix.rotate_left(13).wrapping_mul(0xff51_afd7_ed55_8ccd) ^ u64::from(byte);
        self.len = self.len.saturating_add(1);
    }

    fn push_slice(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.push(b);
        }
    }

    const fn child_path(self, key: Self) -> Self {
        let fnv1a = (self.fnv1a ^ 0xFF).wrapping_mul(0x0100_0000_01b3)
            ^ key.fnv1a.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mix = self.mix.rotate_left(17).wrapping_mul(0xff51_afd7_ed55_8ccd)
            ^ key.mix.rotate_right(11)
            ^ (key.len as u64);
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

struct JsonSchemaTracker {
    keys_by_path: HashMap<KeyDigest, HashSet<KeyDigest>>,
    scopes: HashMap<KeyDigest, ArrayScopeState>,
    total_cells: usize,
}

impl JsonSchemaTracker {
    fn new() -> Self {
        Self {
            keys_by_path: HashMap::new(),
            scopes: HashMap::new(),
            total_cells: 0,
        }
    }

    fn record_array_element(&mut self, array_scope: KeyDigest) -> Result<()> {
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
        if elem_count > MAX_JSON_ROWS {
            return Err(Error::io(format!(
                "JSON array length exceeds maximum allowed row count of {MAX_JSON_ROWS}"
            )));
        }
        self.total_cells = self
            .total_cells
            .saturating_sub(old_cells)
            .saturating_add(new_cells);
        if new_cells > MAX_JSON_CELLS || self.total_cells > MAX_JSON_CELLS {
            return Err(Error::io(format!(
                "JSON columnar cell expansion ({elem_count} elements x {distinct_fields} distinct fields) exceeds maximum allowed limit of {MAX_JSON_CELLS} cells"
            )));
        }
        Ok(())
    }

    fn record_key(
        &mut self,
        object_path: KeyDigest,
        array_scope: KeyDigest,
        key: KeyDigest,
    ) -> Result<()> {
        let entry = self.keys_by_path.entry(object_path).or_default();
        if !entry.insert(key) {
            return Ok(());
        }
        if entry.len() > MAX_JSON_COLUMNS {
            return Err(Error::io(format!(
                "JSON object column count exceeds maximum allowed limit of {MAX_JSON_COLUMNS}"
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
        if new_cells > MAX_JSON_CELLS || self.total_cells > MAX_JSON_CELLS {
            return Err(Error::io(format!(
                "JSON columnar cell expansion ({elem_count} elements x {distinct_fields} distinct fields) exceeds maximum allowed limit of {MAX_JSON_CELLS} cells"
            )));
        }
        Ok(())
    }
}

struct SliceJsonScanner<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SliceJsonScanner<'a> {
    const fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next_byte(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn skip_ws(&mut self) -> Option<u8> {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\n' | b'\r') {
                self.pos += 1;
            } else {
                return Some(b);
            }
        }
        None
    }

    fn scan_hex4(&mut self) -> Result<u16> {
        let mut value: u16 = 0;
        for _ in 0..4 {
            let b = self
                .next_byte()
                .ok_or_else(|| Error::io("Invalid JSON: truncated unicode escape"))?;
            let digit = match b {
                b'0'..=b'9' => u16::from(b - b'0'),
                b'a'..=b'f' => u16::from(b - b'a') + 10,
                b'A'..=b'F' => u16::from(b - b'A') + 10,
                _ => {
                    return Err(Error::io(
                        "Invalid JSON: invalid hex digit in unicode escape",
                    ));
                }
            };
            value = (value << 4) | digit;
        }
        Ok(value)
    }

    fn scan_escape(&mut self, hash_key: bool, digest: &mut KeyDigest) -> Result<()> {
        let esc = self
            .next_byte()
            .ok_or_else(|| Error::io("Invalid JSON: unterminated string escape"))?;
        let simple = match esc {
            b'"' => Some(b'"'),
            b'\\' => Some(b'\\'),
            b'/' => Some(b'/'),
            b'b' => Some(0x08),
            b'f' => Some(0x0c),
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b't' => Some(b'\t'),
            b'u' => None,
            _ => return Err(Error::io("Invalid JSON: invalid escape sequence")),
        };
        if let Some(byte) = simple {
            if hash_key {
                digest.push(byte);
            }
            return Ok(());
        }
        let unit = self.scan_hex4()?;
        let code_point = if (0xd800..=0xdbff).contains(&unit) {
            if self.next_byte() != Some(b'\\') || self.next_byte() != Some(b'u') {
                return Err(Error::io("Invalid JSON: unpaired high surrogate"));
            }
            let low = self.scan_hex4()?;
            if !(0xdc00..=0xdfff).contains(&low) {
                return Err(Error::io("Invalid JSON: invalid low surrogate"));
            }
            0x1_0000 + ((u32::from(unit) - 0xd800) << 10) + (u32::from(low) - 0xdc00)
        } else if (0xdc00..=0xdfff).contains(&unit) {
            return Err(Error::io("Invalid JSON: unpaired low surrogate"));
        } else {
            u32::from(unit)
        };
        let ch = char::from_u32(code_point)
            .ok_or_else(|| Error::io("Invalid JSON: invalid unicode scalar value"))?;
        if hash_key {
            let mut utf8 = [0u8; 4];
            digest.push_slice(ch.encode_utf8(&mut utf8).as_bytes());
        }
        Ok(())
    }

    fn scan_string(&mut self, hash_key: bool) -> Result<KeyDigest> {
        if self.next_byte() != Some(b'"') {
            return Err(Error::io("Invalid JSON: expected '\"'"));
        }
        let mut digest = KeyDigest::new();
        while let Some(b) = self.next_byte() {
            match b {
                b'"' => return Ok(digest),
                b'\\' => self.scan_escape(hash_key, &mut digest)?,
                0x00..=0x1f => {
                    return Err(Error::io(
                        "Invalid JSON: unescaped control character in string",
                    ));
                }
                _ => {
                    if hash_key {
                        digest.push(b);
                    }
                }
            }
        }
        Err(Error::io("Invalid JSON: unterminated string"))
    }

    fn check_primitive_terminator(&self) -> Result<()> {
        if let Some(next) = self.peek()
            && !matches!(next, b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}')
        {
            return Err(Error::io(
                "Invalid JSON: unexpected character after primitive",
            ));
        }
        Ok(())
    }

    fn scan_literal(&mut self, expected: &[u8]) -> Result<()> {
        let end = self.pos.saturating_add(expected.len());
        if self.bytes.get(self.pos..end) != Some(expected) {
            return Err(Error::io("Invalid JSON: invalid literal"));
        }
        self.pos = end;
        self.check_primitive_terminator()
    }

    fn scan_number(&mut self) -> Result<()> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.next_byte() {
            Some(b'0') => {
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(Error::io("Invalid JSON: leading zero in number"));
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(Error::io("Invalid JSON: invalid number")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.next_byte(), Some(b'0'..=b'9')) {
                return Err(Error::io("Invalid JSON: invalid fractional number"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.next_byte(), Some(b'0'..=b'9')) {
                return Err(Error::io("Invalid JSON: invalid exponent in number"));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        self.check_primitive_terminator()
    }

    fn scan_object(
        &mut self,
        depth: usize,
        path: KeyDigest,
        array_scope: KeyDigest,
        tracker: &mut JsonSchemaTracker,
    ) -> Result<()> {
        if depth > MAX_JSON_DEPTH {
            return Err(Error::io(format!(
                "JSON nesting depth exceeds maximum allowed depth of {MAX_JSON_DEPTH}"
            )));
        }
        let _ = self.next_byte(); // '{'
        if self.skip_ws() == Some(b'}') {
            let _ = self.next_byte();
            return Ok(());
        }
        loop {
            if self.skip_ws() != Some(b'"') {
                return Err(Error::io("Invalid JSON: expected object key"));
            }
            let key = self.scan_string(true)?;
            tracker.record_key(path, array_scope, key)?;
            if self.skip_ws() != Some(b':') {
                return Err(Error::io("Invalid JSON: expected ':'"));
            }
            let _ = self.next_byte();
            let child_path = path.child_path(key);
            self.scan_value(depth + 1, child_path, array_scope, tracker)?;
            match self.skip_ws() {
                Some(b',') => {
                    let _ = self.next_byte();
                }
                Some(b'}') => {
                    let _ = self.next_byte();
                    return Ok(());
                }
                _ => return Err(Error::io("Invalid JSON: expected ',' or '}'")),
            }
        }
    }

    fn scan_array(
        &mut self,
        depth: usize,
        path: KeyDigest,
        tracker: &mut JsonSchemaTracker,
    ) -> Result<()> {
        if depth > MAX_JSON_DEPTH {
            return Err(Error::io(format!(
                "JSON nesting depth exceeds maximum allowed depth of {MAX_JSON_DEPTH}"
            )));
        }
        let _ = self.next_byte(); // '['
        if self.skip_ws() == Some(b']') {
            let _ = self.next_byte();
            return Ok(());
        }
        let elem_scope = path.child_array_elem();
        loop {
            tracker.record_array_element(elem_scope)?;
            self.scan_value(depth + 1, elem_scope, elem_scope, tracker)?;
            match self.skip_ws() {
                Some(b',') => {
                    let _ = self.next_byte();
                }
                Some(b']') => {
                    let _ = self.next_byte();
                    return Ok(());
                }
                _ => return Err(Error::io("Invalid JSON: expected ',' or ']'")),
            }
        }
    }

    fn scan_value(
        &mut self,
        depth: usize,
        path: KeyDigest,
        array_scope: KeyDigest,
        tracker: &mut JsonSchemaTracker,
    ) -> Result<()> {
        match self.skip_ws() {
            Some(b'{') => self.scan_object(depth, path, array_scope, tracker),
            Some(b'[') => self.scan_array(depth, path, tracker),
            Some(b'"') => {
                let _ = self.scan_string(false)?;
                Ok(())
            }
            Some(b't') => self.scan_literal(b"true"),
            Some(b'f') => self.scan_literal(b"false"),
            Some(b'n') => self.scan_literal(b"null"),
            Some(b'-' | b'0'..=b'9') => self.scan_number(),
            Some(other) => Err(Error::io(format!(
                "Invalid JSON: unexpected byte 0x{other:02x}"
            ))),
            None => Err(Error::io("Invalid JSON: unexpected EOF")),
        }
    }
}

fn detect_polars_compression_magic(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        return Some("gzip");
    }
    if bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        return Some("zstd");
    }
    if matches!(bytes.get(..2), Some([0x78, 0x01 | 0x5e | 0x9c | 0xda])) {
        return Some("zlib");
    }
    None
}

fn prevalidate_json_bytes(bytes: &[u8]) -> Result<()> {
    if bytes.starts_with(b"\xfe\xff") || bytes.starts_with(b"\xff\xfe") {
        return Err(Error::io("Unsupported UTF-16 BOM in JSON input"));
    }
    let body = bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes);
    if body.starts_with(b"\xfe\xff") || body.starts_with(b"\xff\xfe") {
        return Err(Error::io("Unsupported UTF-16 BOM in JSON input"));
    }
    if let Some(algo) = detect_polars_compression_magic(body) {
        return Err(Error::io(format!(
            "Compressed {algo} file detected; open it using the corresponding compression driver (e.g. gzip:// or zstd://) instead"
        )));
    }

    let mut scanner = SliceJsonScanner::new(body);
    if scanner.skip_ws().is_none() {
        return Err(Error::io("JSON file is empty"));
    }
    let mut tracker = JsonSchemaTracker::new();
    let root = KeyDigest::new();
    scanner.scan_value(0, root, root, &mut tracker)?;
    if scanner.skip_ws().is_some() {
        return Err(Error::io(
            "Invalid JSON: unexpected trailing data after root value",
        ));
    }
    Ok(())
}

fn read_json(
    file_name: &str,
    infer_schema_length: Option<NonZeroUsize>,
    ignore_errors: bool,
    max_bytes: u64,
) -> Result<polars::frame::DataFrame> {
    let file = open_regular_file(Path::new(file_name))?;
    let file_len = file.metadata()?.len();
    if file_len > max_bytes {
        return Err(Error::io(format!(
            "JSON file size ({file_len} bytes) exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }
    let capacity = usize::try_from(file_len).unwrap_or(0).min(16 * 1024 * 1024);
    let mut bytes = Vec::with_capacity(capacity);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(Error::io(format!(
            "JSON file exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }

    prevalidate_json_bytes(&bytes)?;

    let df = JsonReader::new(Cursor::new(bytes))
        .infer_schema_len(infer_schema_length)
        .with_ignore_errors(ignore_errors)
        .finish()
        .map_err(|error| Error::io(error.to_string()))?;
    if df.height() > MAX_JSON_ROWS {
        return Err(Error::io(format!(
            "JSON file exceeds maximum allowed row count of {MAX_JSON_ROWS}"
        )));
    }
    let max_bytes_usize = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    if df.estimated_size() > max_bytes_usize {
        return Err(Error::io(format!(
            "JSON in-memory size exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }
    Ok(df)
}

rsql_driver::impl_dyn_driver!(Driver);

#[cfg(test)]
mod test {
    use super::*;
    use rsql_driver::{ConnectionExt, Driver as DynDriver, QueryResultExt, Value};
    use rsql_driver_test_utils::dataset_url;

    fn database_url() -> String {
        dataset_url("json", "users.json")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_driver_connect() -> Result<()> {
        let database_url = database_url();
        let driver = Driver;
        let mut connection = DynDriver::connect(&driver, &database_url).await?;
        assert_eq!(database_url, connection.url());
        connection.close().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_connection_interface() -> Result<()> {
        let database_url = database_url();
        let driver = Driver;
        let mut connection = DynDriver::connect(&driver, &database_url).await?;

        let mut query_result = connection
            .query("SELECT id, name FROM users ORDER BY id", ())
            .await?;

        let columns: Vec<&str> = query_result.schema().column_names().collect();
        assert_eq!(columns, vec!["id", "name"]);
        assert_eq!(
            query_result
                .next()
                .await?
                .expect("expected row")
                .to_owned_values()
                .expect("valid row"),
            vec![Value::I64(1), Value::String("John Doe".to_string())]
        );
        assert_eq!(
            query_result
                .next()
                .await?
                .expect("expected row")
                .to_owned_values()
                .expect("valid row"),
            vec![Value::I64(2), Value::String("Jane Smith".to_string())]
        );
        assert!(query_result.next().await?.is_none());
        drop(query_result);

        connection.close().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_json_connect_options() {
        let base = database_url();
        let driver = Driver;
        assert!(
            DynDriver::connect(&driver, &format!("{base}?infer_schema_length=0"))
                .await
                .is_ok()
        );
        assert!(
            DynDriver::connect(&driver, &format!("{base}?infer_schema_length=50"))
                .await
                .is_ok()
        );
        assert!(
            DynDriver::connect(&driver, &format!("{base}?ignore_errors=true"))
                .await
                .is_err()
        );
        assert!(
            DynDriver::connect(&driver, &format!("{base}?infer_schema_length=bad"))
                .await
                .is_err()
        );
    }

    fn json_file_url(path: &Path) -> String {
        Url::from_file_path(path)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "json://", 1)
    }

    fn build_wide_struct_json(prefix: &str, count: usize) -> String {
        use std::fmt::Write as _;
        let mut out = String::from("{");
        for i in 0..count {
            if i > 0 {
                out.push(',');
            }
            write!(out, "\"{prefix}{i}\":1").expect("write");
        }
        out.push('}');
        out
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_json_bom_valid_and_malicious_prevalidation() -> Result<()> {
        let driver = Driver;
        let pid = std::process::id();

        // Valid UTF-8 BOM-prefixed JSON succeeds end-to-end.
        let valid_path = std::env::temp_dir().join(format!("rsql_json_bom_valid_{pid}.json"));
        let mut valid_bytes = UTF8_BOM.to_vec();
        valid_bytes.extend_from_slice(br#"[{"id":1,"name":"Alice"},{"id":2,"name":"Bob"}]"#);
        std::fs::write(&valid_path, &valid_bytes)?;
        let valid_url = json_file_url(&valid_path);
        let stem = valid_path
            .file_stem()
            .expect("stem")
            .to_string_lossy()
            .to_string();
        let mut conn = DynDriver::connect(&driver, &valid_url).await?;
        let mut qr = conn
            .query(&format!("SELECT id, name FROM {stem} ORDER BY id"), ())
            .await?;
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::I64(1), Value::String("Alice".to_string())])
        );
        drop(qr);
        conn.close().await?;
        drop(std::fs::remove_file(&valid_path));

        // UTF-8 BOM must NOT bypass column/depth/cell prevalidation.
        let wide_obj = build_wide_struct_json("k", MAX_JSON_COLUMNS + 1);
        let mut bom_wide = UTF8_BOM.to_vec();
        bom_wide.push(b'[');
        bom_wide.extend_from_slice(wide_obj.as_bytes());
        bom_wide.push(b']');
        assert!(prevalidate_json_bytes(&bom_wide).is_err());

        let wide_path = std::env::temp_dir().join(format!("rsql_json_bom_wide_{pid}.json"));
        std::fs::write(&wide_path, &bom_wide)?;
        let wide_res = DynDriver::connect(&driver, &json_file_url(&wide_path)).await;
        drop(std::fs::remove_file(&wide_path));
        assert!(wide_res.is_err());

        let mut bom_deep = UTF8_BOM.to_vec();
        bom_deep.extend(std::iter::repeat_n(b'[', MAX_JSON_DEPTH + 3));
        bom_deep.extend(std::iter::repeat_n(b']', MAX_JSON_DEPTH + 3));
        assert!(prevalidate_json_bytes(&bom_deep).is_err());

        // UTF-16 BE/LE BOMs, unexpected leading bytes, and trailing non-whitespace bytes rejected.
        assert!(prevalidate_json_bytes(b"\xfe\xff{}").is_err());
        assert!(prevalidate_json_bytes(b"\xff\xfe{}").is_err());
        assert!(prevalidate_json_bytes(b"\xef\xbb\xbf\xfe\xff{}").is_err());
        assert!(prevalidate_json_bytes(b"\xef\xbb\xbf\xef\xbb\xbf{}").is_err());
        assert!(prevalidate_json_bytes(br#"[{"id":1}] trailing"#).is_err());
        assert!(prevalidate_json_bytes(br#"{"id":1} {"id":2}"#).is_err());
        assert!(prevalidate_json_bytes(b"xyz").is_err());
        assert!(prevalidate_json_bytes(b"\x00{}").is_err());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_json_compressed_magic_bytes_rejected_without_panic() {
        let driver = Driver;
        let pid = std::process::id();
        let payloads: [(&str, &[u8]); 6] = [
            ("gz", b"\x1f\x8b\x08\x00\x00\x00\x00\x00"),
            ("zst", b"\x28\xb5\x2f\xfd\x00\x00\x00\x00"),
            ("zlib_01", b"\x78\x01\x01\x00\x00\xff\xff"),
            ("zlib_5e", b"\x78\x5e\x01\x00\x00\xff\xff"),
            ("zlib_9c", b"\x78\x9c\x01\x00\x00\xff\xff"),
            ("zlib_da", b"\x78\xda\x01\x00\x00\xff\xff"),
        ];

        for (label, magic) in payloads {
            for with_bom in [false, true] {
                let mut bytes = Vec::new();
                if with_bom {
                    bytes.extend_from_slice(UTF8_BOM);
                }
                bytes.extend_from_slice(magic);
                assert!(
                    prevalidate_json_bytes(&bytes).is_err(),
                    "{label} (bom={with_bom}) must be rejected by prevalidation"
                );

                let path = std::env::temp_dir()
                    .join(format!("rsql_json_magic_{label}_{with_bom}_{pid}.json"));
                std::fs::write(&path, &bytes).expect("write magic payload");
                let res = DynDriver::connect(&driver, &json_file_url(&path)).await;
                drop(std::fs::remove_file(&path));
                assert!(
                    res.is_err(),
                    "{label} (bom={with_bom}) must return Err instead of panicking"
                );
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_json_cross_row_nested_list_struct_schema_union_rejected() {
        let wide = build_wide_struct_json("k", 4_000);

        // Forward order: row 0 defines 4,000 struct fields inside `a[]`, rows 1..2000 are narrow.
        let mut forward = String::from("[{\"a\":[");
        forward.push_str(&wide);
        forward.push_str("]}");
        for _ in 0..2_000 {
            forward.push_str(",{\"a\":[{\"k0\":1}]}");
        }
        forward.push(']');
        assert!(prevalidate_json_bytes(forward.as_bytes()).is_err());

        // End-to-end check through `Driver::connect`
        let path = std::env::temp_dir().join(format!(
            "rsql_json_nested_list_bomb_{}.json",
            std::process::id()
        ));
        std::fs::write(&path, forward.as_bytes()).expect("write bomb");
        let res = DynDriver::connect(&Driver, &json_file_url(&path)).await;
        drop(std::fs::remove_file(&path));
        assert!(res.is_err());

        // Reverse order: 2,000 narrow rows followed by 1 wide row.
        let mut reverse = String::from("[");
        for i in 0..2_000 {
            if i > 0 {
                reverse.push(',');
            }
            reverse.push_str("{\"a\":[{}]}");
        }
        reverse.push_str(",{\"a\":[");
        reverse.push_str(&wide);
        reverse.push_str("]}]");
        assert!(prevalidate_json_bytes(reverse.as_bytes()).is_err());

        // Nested struct inside nested list (`a[].b.k0..k3999`).
        let mut nested_struct = String::from("[{\"a\":[{\"b\":");
        nested_struct.push_str(&wide);
        nested_struct.push_str("}]}");
        for _ in 0..2_000 {
            nested_struct.push_str(",{\"a\":[{}]}");
        }
        nested_struct.push(']');
        assert!(prevalidate_json_bytes(nested_struct.as_bytes()).is_err());

        // Unicode-escaped key alias (`"\u0061"` vs `"a"`) must unify to the same path scope.
        let mut escaped_alias = String::from("[{\"\\u0061\":[");
        escaped_alias.push_str(&wide);
        escaped_alias.push_str("]}");
        for _ in 0..2_000 {
            escaped_alias.push_str(",{\"a\":[{\"k0\":1}]}");
        }
        escaped_alias.push(']');
        assert!(prevalidate_json_bytes(escaped_alias.as_bytes()).is_err());
    }
}
