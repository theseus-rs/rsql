use file_type::FileType;
use polars::frame::DataFrame;
use polars::io::SerReader;
use polars::prelude::{
    ArrayRef, ArrowDataType, BinaryType, Column, DataType, Field, IntoLazy, JsonFormat, JsonReader,
    LargeListArray, PolarsDataType, Schema, Series, StringType, StructType,
};
use polars_sql::SQLContext;
use rsql_driver::{
    Error, Result, TypedDriver, UrlExtension, open_regular_file, parse_bounded_byte_limit,
};
use rsql_driver_polars::Connection;
use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, Read};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use url::Url;

const DEFAULT_MAX_JSONL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_JSONL_ROWS: usize = 5_000_000;
const MAX_JSONL_COLUMNS: usize = 4_096;
const MAX_JSONL_CELLS: usize = 5_000_000;
const MAX_JSONL_DEPTH: usize = 128;
const MAX_JSONL_KEY_BYTES: usize = 4_096;
const MAX_JSONL_SCHEMA_KEY_BYTES: usize = 256 * 1024;
const MAX_JSONL_TOTAL_DISTINCT_KEYS: usize = 16_384;
const MAX_JSONL_SCHEMA_SCOPES: usize = 16_384;
const MAX_JSONL_WEIGHTED_SCHEMA_NODES: usize = 32_768;
const MAX_JSONL_WEIGHTED_SCHEMA_KEY_BYTES: usize = 2 * 1024 * 1024;
const MAX_JSONL_SCANNED_ENTRIES: usize = MAX_JSONL_CELLS * 4;
const MAX_SIMD_JSON_FLOAT_EXPONENT: i32 = 10_000;
const BYTES_PER_ROW_ENTRY: u64 = 256;
const ROW_OVERHEAD_BYTES: usize = 8;
const SCHEMA_NODE_OVERHEAD_BYTES: usize = 128;
const DISTINCT_KEY_OVERHEAD_BYTES: usize = 64;
const UTF8_VIEW_SLOT_BYTES: usize = 16;
const UTF8_VIEW_MAX_INLINE_LEN: u32 = 12;
const UTF8_VIEW_MAX_INLINE_LEN_USIZE: usize = 12;
const UTF8_VIEW_BLOCK_SIZE: usize = 8 * 1024;
const UTF8_VIEW_BUFFER_OVERHEAD_BYTES: usize = 64;
const UTF8_VIEW_MAX_BUFFER_BYTES: usize = 0x7fff_ffff;
const UTF8_BOM: &[u8; 3] = b"\xef\xbb\xbf";

const KIND_NULL: u8 = 0;
const KIND_STRING: u8 = 1 << 0;
const KIND_NUMBER: u8 = 1 << 1;
const KIND_BOOL: u8 = 1 << 2;
const KIND_ARRAY: u8 = 1 << 3;
const KIND_OBJECT: u8 = 1 << 4;

const fn may_become_string(seen_kinds: u8, ignore_errors: bool) -> bool {
    if (seen_kinds & KIND_STRING) != 0 {
        return true;
    }
    ignore_errors && (seen_kinds & (KIND_ARRAY | KIND_OBJECT)) != 0 && seen_kinds.count_ones() > 1
}

const fn compute_per_chunk_schema_bytes(
    weighted_schema_key_bytes: usize,
    weighted_schema_nodes: usize,
    total_distinct_keys: usize,
) -> usize {
    weighted_schema_key_bytes
        .saturating_add(weighted_schema_nodes.saturating_mul(SCHEMA_NODE_OVERHEAD_BYTES))
        .saturating_add(total_distinct_keys.saturating_mul(DISTINCT_KEY_OVERHEAD_BYTES))
}

enum ScanError {
    Syntax(String),
    Limit(String),
}

impl ScanError {
    fn syntax(msg: impl Into<String>) -> Self {
        Self::Syntax(msg.into())
    }

    fn limit(msg: impl Into<String>) -> Self {
        Self::Limit(msg.into())
    }

    fn into_driver_error(self) -> Error {
        match self {
            Self::Syntax(msg) | Self::Limit(msg) => Error::io(msg),
        }
    }
}

type ScanResult<T> = std::result::Result<T, ScanError>;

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

    fn from_bytes(bytes: &[u8]) -> Self {
        let mut digest = Self::new();
        digest.push_slice(bytes);
        digest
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

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
enum FieldClass {
    Compact = 0,
    Wide = 1,
    String = 2,
}

impl FieldClass {
    const fn bytes_per_cell(self) -> usize {
        match self {
            Self::Compact => 1,
            Self::Wide => 8,
            Self::String => UTF8_VIEW_SLOT_BYTES,
        }
    }

    const fn from_first_byte(first: u8) -> Self {
        match first {
            b'"' => Self::String,
            b'-' | b'0'..=b'9' | b'[' => Self::Wide,
            _ => Self::Compact,
        }
    }
}

#[derive(Clone, Copy)]
struct FieldTrackState {
    class: FieldClass,
    seen_kinds: u8,
    has_long_value: bool,
    billed_long_string: bool,
}

impl FieldTrackState {
    const fn new(class: FieldClass) -> Self {
        Self {
            class,
            seen_kinds: KIND_NULL,
            has_long_value: false,
            billed_long_string: false,
        }
    }
}

#[derive(Clone, Copy)]
struct ArrayScopeState {
    elem_count: usize,
    populated_elem_count: usize,
    distinct_fields: usize,
    wide_fields: usize,
    string_fields: usize,
    elem_class: FieldClass,
    elem_seen_kinds: u8,
    elem_has_long_value: bool,
    billed_long_string: bool,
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

    const fn add_field_class(&mut self, class: FieldClass) {
        match class {
            FieldClass::Compact => {}
            FieldClass::Wide => self.wide_fields = self.wide_fields.saturating_add(1),
            FieldClass::String => self.string_fields = self.string_fields.saturating_add(1),
        }
    }

    const fn upgrade_field_class(&mut self, prev: FieldClass, next: FieldClass) {
        match prev {
            FieldClass::Compact => {}
            FieldClass::Wide => self.wide_fields = self.wide_fields.saturating_sub(1),
            FieldClass::String => self.string_fields = self.string_fields.saturating_sub(1),
        }
        self.add_field_class(next);
    }

    fn estimated_bytes(self) -> u64 {
        if self.populated_elem_count == 0 {
            return 0;
        }
        let elem_bytes = self.elem_class.bytes_per_cell();
        let bytes_per_elem = if self.distinct_fields == 0 {
            elem_bytes
        } else {
            let compact_fields = self
                .distinct_fields
                .saturating_sub(self.wide_fields)
                .saturating_sub(self.string_fields);
            let struct_bytes = self
                .string_fields
                .saturating_mul(UTF8_VIEW_SLOT_BYTES)
                .saturating_add(self.wide_fields.saturating_mul(8))
                .saturating_add(compact_fields);
            struct_bytes.max(elem_bytes)
        };
        u64::try_from(self.populated_elem_count)
            .unwrap_or(u64::MAX)
            .saturating_mul(u64::try_from(bytes_per_elem).unwrap_or(u64::MAX))
    }
}

#[derive(Clone, Copy)]
struct TrackerCounters {
    total_cells: usize,
    total_estimated_cell_bytes: u64,
    total_schema_key_bytes: usize,
    total_distinct_keys: usize,
    weighted_schema_nodes: usize,
    weighted_schema_key_bytes: usize,
    long_string_fields: usize,
}

impl TrackerCounters {
    const fn new() -> Self {
        Self {
            total_cells: 0,
            total_estimated_cell_bytes: 0,
            total_schema_key_bytes: 0,
            total_distinct_keys: 0,
            weighted_schema_nodes: 0,
            weighted_schema_key_bytes: 0,
            long_string_fields: 0,
        }
    }

    const fn per_chunk_schema_bytes(self) -> usize {
        compute_per_chunk_schema_bytes(
            self.weighted_schema_key_bytes,
            self.weighted_schema_nodes,
            self.total_distinct_keys,
        )
    }
}

struct JsonlSchemaTracker {
    keys_by_path: HashMap<KeyDigest, HashMap<KeyDigest, FieldTrackState>>,
    scopes: HashMap<KeyDigest, ArrayScopeState>,
    counters: TrackerCounters,
    total_scanned_entries: usize,
    row_entries: usize,
    max_bytes: u64,
    track_undo: bool,
    undo_keys: Vec<(KeyDigest, KeyDigest, Option<FieldTrackState>)>,
    undo_scopes: Vec<(KeyDigest, Option<ArrayScopeState>)>,
    undo_scope_seen: HashSet<KeyDigest>,
}

impl JsonlSchemaTracker {
    fn new(track_undo: bool, max_bytes: u64) -> Self {
        Self {
            keys_by_path: HashMap::new(),
            scopes: HashMap::new(),
            counters: TrackerCounters::new(),
            total_scanned_entries: 0,
            row_entries: 0,
            max_bytes,
            track_undo,
            undo_keys: Vec::new(),
            undo_scopes: Vec::new(),
            undo_scope_seen: HashSet::new(),
        }
    }

    const fn begin_line(&mut self) -> TrackerCounters {
        self.row_entries = 0;
        self.counters
    }

    fn record_undo_scope(&mut self, scope: KeyDigest) {
        if self.track_undo && self.undo_scope_seen.insert(scope) {
            self.undo_scopes
                .push((scope, self.scopes.get(&scope).copied()));
        }
    }

    fn clear_undo(&mut self) {
        self.undo_keys.clear();
        if self.undo_keys.capacity() > 1_024 {
            self.undo_keys.shrink_to(1_024);
        }
        self.undo_scopes.clear();
        if self.undo_scopes.capacity() > 1_024 {
            self.undo_scopes.shrink_to(1_024);
        }
        self.undo_scope_seen.clear();
        if self.undo_scope_seen.capacity() > 1_024 {
            self.undo_scope_seen.shrink_to(1_024);
        }
    }

    fn commit_line(&mut self) {
        if self.track_undo {
            self.clear_undo();
        }
    }

    fn rollback_line(&mut self, snapshot: TrackerCounters) {
        self.counters = snapshot;
        for (path, key, prev_class) in self.undo_keys.drain(..).rev() {
            if let Entry::Occupied(mut occupied) = self.keys_by_path.entry(path) {
                if let Some(prev) = prev_class {
                    occupied.get_mut().insert(key, prev);
                } else {
                    occupied.get_mut().remove(&key);
                    if occupied.get().is_empty() {
                        occupied.remove();
                    }
                }
            }
        }
        for (scope, prev) in self.undo_scopes.drain(..) {
            if let Some(prev_state) = prev {
                self.scopes.insert(scope, prev_state);
            } else {
                self.scopes.remove(&scope);
            }
        }
        self.clear_undo();
    }

    fn check_estimated_cell_bytes(&self) -> ScanResult<()> {
        let variadic_peak_bytes = u64::try_from(self.counters.long_string_fields)
            .unwrap_or(u64::MAX)
            .saturating_mul(UTF8_VIEW_BLOCK_SIZE as u64);
        if variadic_peak_bytes > self.max_bytes {
            return Err(ScanError::limit(format!(
                "JSONL variadic string buffer footprint ({variadic_peak_bytes} bytes for {} long-string fields) exceeds memory budget of {} bytes",
                self.counters.long_string_fields, self.max_bytes
            )));
        }
        let total_estimated = self
            .counters
            .total_estimated_cell_bytes
            .saturating_add(variadic_peak_bytes);
        if total_estimated > self.max_bytes {
            return Err(ScanError::limit(format!(
                "JSONL estimated columnar buffer size ({total_estimated} bytes) exceeds memory budget of {} bytes",
                self.max_bytes
            )));
        }
        Ok(())
    }

    fn charge_scanned_entry(&mut self) -> ScanResult<()> {
        self.row_entries = self.row_entries.saturating_add(1);
        let row_budget_bytes = u64::try_from(self.row_entries)
            .unwrap_or(u64::MAX)
            .saturating_mul(BYTES_PER_ROW_ENTRY);
        if row_budget_bytes > self.max_bytes {
            return Err(ScanError::limit(format!(
                "JSONL single-row structural entry count ({}) exceeds memory budget of {} bytes",
                self.row_entries, self.max_bytes
            )));
        }
        self.total_scanned_entries = self.total_scanned_entries.saturating_add(1);
        if self.total_scanned_entries > MAX_JSONL_SCANNED_ENTRIES {
            return Err(ScanError::limit(format!(
                "JSONL scanned entry count exceeds maximum allowed limit of {MAX_JSONL_SCANNED_ENTRIES}"
            )));
        }
        Ok(())
    }

    fn charge_weighted_schema_node(
        &mut self,
        depth: usize,
        billed_key_bytes: Option<usize>,
    ) -> ScanResult<()> {
        let depth_weight = depth.saturating_add(1);
        self.counters.weighted_schema_nodes = self
            .counters
            .weighted_schema_nodes
            .saturating_add(depth_weight);
        if self.counters.weighted_schema_nodes > MAX_JSONL_WEIGHTED_SCHEMA_NODES {
            return Err(ScanError::limit(format!(
                "JSONL depth-weighted schema complexity ({}) exceeds maximum allowed limit of {MAX_JSONL_WEIGHTED_SCHEMA_NODES}",
                self.counters.weighted_schema_nodes
            )));
        }
        if let Some(key_bytes) = billed_key_bytes {
            let weighted_bytes = depth_weight.saturating_mul(key_bytes);
            self.counters.weighted_schema_key_bytes = self
                .counters
                .weighted_schema_key_bytes
                .saturating_add(weighted_bytes);
            if self.counters.weighted_schema_key_bytes > MAX_JSONL_WEIGHTED_SCHEMA_KEY_BYTES {
                return Err(ScanError::limit(format!(
                    "JSONL depth-weighted schema key bytes ({}) exceeds maximum allowed limit of {MAX_JSONL_WEIGHTED_SCHEMA_KEY_BYTES} bytes",
                    self.counters.weighted_schema_key_bytes
                )));
            }
        }
        // `DataFrame::try_from(arr.clone())` clones the full nested Arrow schema tree at batch
        // deserialization peak, so require 2x per-chunk schema metadata to fit within `max_bytes`.
        let peak_schema_bytes = u64::try_from(self.counters.per_chunk_schema_bytes())
            .unwrap_or(u64::MAX)
            .saturating_mul(2);
        if peak_schema_bytes > self.max_bytes {
            return Err(ScanError::limit(format!(
                "JSONL schema metadata footprint ({peak_schema_bytes} bytes peak) exceeds memory budget of {} bytes",
                self.max_bytes
            )));
        }
        Ok(())
    }

    fn record_array_element(
        &mut self,
        array_scope: KeyDigest,
        depth: usize,
        elem_class: FieldClass,
        populated: bool,
    ) -> ScanResult<()> {
        self.charge_scanned_entry()?;
        self.record_undo_scope(array_scope);
        let (old_cells, new_cells, old_bytes, new_bytes, elem_count, distinct_fields, is_new_scope) =
            match self.scopes.entry(array_scope) {
                Entry::Occupied(mut occupied) => {
                    let state = occupied.get_mut();
                    let old = state.cells();
                    let old_b = state.estimated_bytes();
                    state.elem_count = state.elem_count.saturating_add(1);
                    if populated {
                        state.populated_elem_count = state.populated_elem_count.saturating_add(1);
                        if elem_class > state.elem_class {
                            state.elem_class = elem_class;
                        }
                    }
                    (
                        old,
                        state.cells(),
                        old_b,
                        state.estimated_bytes(),
                        state.elem_count,
                        state.distinct_fields,
                        false,
                    )
                }
                Entry::Vacant(vacant) => {
                    let state = vacant.insert(ArrayScopeState {
                        elem_count: 1,
                        populated_elem_count: usize::from(populated),
                        distinct_fields: 0,
                        wide_fields: 0,
                        string_fields: 0,
                        elem_class: if populated {
                            elem_class
                        } else {
                            FieldClass::Compact
                        },
                        elem_seen_kinds: KIND_NULL,
                        elem_has_long_value: false,
                        billed_long_string: false,
                    });
                    (
                        0,
                        state.cells(),
                        0,
                        state.estimated_bytes(),
                        state.elem_count,
                        state.distinct_fields,
                        true,
                    )
                }
            };
        if is_new_scope {
            if self.scopes.len() > MAX_JSONL_SCHEMA_SCOPES {
                return Err(ScanError::limit(format!(
                    "JSONL schema scope count exceeds maximum allowed limit of {MAX_JSONL_SCHEMA_SCOPES}"
                )));
            }
            self.charge_weighted_schema_node(depth, None)?;
        }
        if elem_count > MAX_JSONL_ROWS {
            return Err(ScanError::limit(format!(
                "JSONL array length exceeds maximum allowed row count of {MAX_JSONL_ROWS}"
            )));
        }
        self.counters.total_cells = self
            .counters
            .total_cells
            .saturating_sub(old_cells)
            .saturating_add(new_cells);
        if new_cells > MAX_JSONL_CELLS || self.counters.total_cells > MAX_JSONL_CELLS {
            return Err(ScanError::limit(format!(
                "JSONL columnar cell expansion ({elem_count} elements x {distinct_fields} distinct fields) exceeds maximum allowed limit of {MAX_JSONL_CELLS} cells"
            )));
        }
        self.counters.total_estimated_cell_bytes = self
            .counters
            .total_estimated_cell_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.check_estimated_cell_bytes()
    }

    fn upgrade_key_class(
        &mut self,
        object_path: KeyDigest,
        array_scope: KeyDigest,
        key: KeyDigest,
        prev_state: FieldTrackState,
        new_class: FieldClass,
    ) -> ScanResult<()> {
        if self.track_undo {
            self.undo_keys.push((object_path, key, Some(prev_state)));
        }
        self.record_undo_scope(array_scope);
        if let Some(state) = self.scopes.get_mut(&array_scope) {
            let old_bytes = state.estimated_bytes();
            state.upgrade_field_class(prev_state.class, new_class);
            let new_bytes = state.estimated_bytes();
            self.counters.total_estimated_cell_bytes = self
                .counters
                .total_estimated_cell_bytes
                .saturating_sub(old_bytes)
                .saturating_add(new_bytes);
            self.check_estimated_cell_bytes()?;
        }
        Ok(())
    }

    fn record_new_key_in_scope(
        &mut self,
        array_scope: KeyDigest,
        field_class: FieldClass,
    ) -> ScanResult<()> {
        self.record_undo_scope(array_scope);
        let (old_cells, new_cells, old_bytes, new_bytes, elem_count, distinct_fields, is_new_scope) =
            match self.scopes.entry(array_scope) {
                Entry::Occupied(mut occupied) => {
                    let state = occupied.get_mut();
                    let old = state.cells();
                    let old_b = state.estimated_bytes();
                    state.distinct_fields = state.distinct_fields.saturating_add(1);
                    state.add_field_class(field_class);
                    (
                        old,
                        state.cells(),
                        old_b,
                        state.estimated_bytes(),
                        state.elem_count,
                        state.distinct_fields,
                        false,
                    )
                }
                Entry::Vacant(vacant) => {
                    let mut initial = ArrayScopeState {
                        elem_count: 1,
                        populated_elem_count: 1,
                        distinct_fields: 1,
                        wide_fields: 0,
                        string_fields: 0,
                        elem_class: FieldClass::Compact,
                        elem_seen_kinds: KIND_NULL,
                        elem_has_long_value: false,
                        billed_long_string: false,
                    };
                    initial.add_field_class(field_class);
                    let state = vacant.insert(initial);
                    (
                        0,
                        state.cells(),
                        0,
                        state.estimated_bytes(),
                        state.elem_count,
                        state.distinct_fields,
                        true,
                    )
                }
            };
        if is_new_scope && self.scopes.len() > MAX_JSONL_SCHEMA_SCOPES {
            return Err(ScanError::limit(format!(
                "JSONL schema scope count exceeds maximum allowed limit of {MAX_JSONL_SCHEMA_SCOPES}"
            )));
        }
        self.counters.total_cells = self
            .counters
            .total_cells
            .saturating_sub(old_cells)
            .saturating_add(new_cells);
        if new_cells > MAX_JSONL_CELLS || self.counters.total_cells > MAX_JSONL_CELLS {
            return Err(ScanError::limit(format!(
                "JSONL columnar cell expansion ({elem_count} elements x {distinct_fields} distinct fields) exceeds maximum allowed limit of {MAX_JSONL_CELLS} cells"
            )));
        }
        self.counters.total_estimated_cell_bytes = self
            .counters
            .total_estimated_cell_bytes
            .saturating_sub(old_bytes)
            .saturating_add(new_bytes);
        self.check_estimated_cell_bytes()
    }

    fn record_key(
        &mut self,
        object_path: KeyDigest,
        array_scope: KeyDigest,
        key: KeyDigest,
        depth: usize,
        field_class: FieldClass,
    ) -> ScanResult<()> {
        if key.len > MAX_JSONL_KEY_BYTES {
            return Err(ScanError::limit(format!(
                "JSONL object key length ({}) exceeds maximum allowed limit of {MAX_JSONL_KEY_BYTES} bytes",
                key.len
            )));
        }
        let entry = self.keys_by_path.entry(object_path).or_default();
        if let Some(existing_state) = entry.get_mut(&key) {
            let prev_state = *existing_state;
            if field_class <= prev_state.class {
                return Ok(());
            }
            existing_state.class = field_class;
            return self.upgrade_key_class(object_path, array_scope, key, prev_state, field_class);
        }
        entry.insert(key, FieldTrackState::new(field_class));
        if self.track_undo {
            self.undo_keys.push((object_path, key, None));
        }
        if entry.len() > MAX_JSONL_COLUMNS {
            return Err(ScanError::limit(format!(
                "JSONL object column count exceeds maximum allowed limit of {MAX_JSONL_COLUMNS}"
            )));
        }
        if self.keys_by_path.len() > MAX_JSONL_SCHEMA_SCOPES {
            return Err(ScanError::limit(format!(
                "JSONL distinct object path count exceeds maximum allowed limit of {MAX_JSONL_SCHEMA_SCOPES}"
            )));
        }
        self.counters.total_distinct_keys = self.counters.total_distinct_keys.saturating_add(1);
        if self.counters.total_distinct_keys > MAX_JSONL_TOTAL_DISTINCT_KEYS {
            return Err(ScanError::limit(format!(
                "JSONL total distinct key count ({}) exceeds maximum allowed limit of {MAX_JSONL_TOTAL_DISTINCT_KEYS}",
                self.counters.total_distinct_keys
            )));
        }
        let billed_key_bytes = key.len.max(1);
        self.counters.total_schema_key_bytes = self
            .counters
            .total_schema_key_bytes
            .saturating_add(billed_key_bytes);
        if self.counters.total_schema_key_bytes > MAX_JSONL_SCHEMA_KEY_BYTES {
            return Err(ScanError::limit(format!(
                "JSONL total schema key bytes ({}) exceeds maximum allowed limit of {MAX_JSONL_SCHEMA_KEY_BYTES} bytes",
                self.counters.total_schema_key_bytes
            )));
        }
        self.charge_weighted_schema_node(depth, Some(billed_key_bytes))?;
        self.record_new_key_in_scope(array_scope, field_class)
    }

    fn record_key_value_info(
        &mut self,
        object_path: KeyDigest,
        key: KeyDigest,
        value_kind: u8,
        is_long: bool,
    ) -> ScanResult<()> {
        if value_kind == KIND_NULL {
            return Ok(());
        }
        let ignore_errors = self.track_undo;
        let Some(state) = self
            .keys_by_path
            .get_mut(&object_path)
            .and_then(|map| map.get_mut(&key))
        else {
            return Ok(());
        };
        let prev = *state;
        let next_kinds = prev.seen_kinds | value_kind;
        let next_long = prev.has_long_value || is_long;
        let should_bill =
            !prev.billed_long_string && next_long && may_become_string(next_kinds, ignore_errors);
        if next_kinds == prev.seen_kinds && next_long == prev.has_long_value && !should_bill {
            return Ok(());
        }
        if self.track_undo {
            self.undo_keys.push((object_path, key, Some(prev)));
        }
        state.seen_kinds = next_kinds;
        state.has_long_value = next_long;
        if should_bill {
            state.billed_long_string = true;
            self.counters.long_string_fields = self.counters.long_string_fields.saturating_add(1);
            return self.check_estimated_cell_bytes();
        }
        Ok(())
    }

    fn record_array_elem_value_info(
        &mut self,
        array_scope: KeyDigest,
        elem_kind: u8,
        is_long: bool,
    ) -> ScanResult<()> {
        if elem_kind == KIND_NULL {
            return Ok(());
        }
        let ignore_errors = self.track_undo;
        let Some(&prev) = self.scopes.get(&array_scope) else {
            return Ok(());
        };
        let next_kinds = prev.elem_seen_kinds | elem_kind;
        let next_long = prev.elem_has_long_value || is_long;
        let should_bill =
            !prev.billed_long_string && next_long && may_become_string(next_kinds, ignore_errors);
        if next_kinds == prev.elem_seen_kinds
            && next_long == prev.elem_has_long_value
            && !should_bill
        {
            return Ok(());
        }
        self.record_undo_scope(array_scope);
        if let Some(state) = self.scopes.get_mut(&array_scope) {
            state.elem_seen_kinds = next_kinds;
            state.elem_has_long_value = next_long;
            if should_bill {
                state.billed_long_string = true;
                self.counters.long_string_fields =
                    self.counters.long_string_fields.saturating_add(1);
                return self.check_estimated_cell_bytes();
            }
        }
        Ok(())
    }
}

struct ScanContext<'a, 'b> {
    tracker: &'b mut JsonlSchemaTracker,
    seen_keys_pool: &'b mut Vec<HashSet<Cow<'a, str>>>,
}

impl<'a> ScanContext<'a, '_> {
    fn take_seen_keys(&mut self) -> HashSet<Cow<'a, str>> {
        self.seen_keys_pool.pop().unwrap_or_default()
    }

    fn return_seen_keys(&mut self, depth: usize, mut set: HashSet<Cow<'a, str>>) {
        set.clear();
        if depth > 0 && set.capacity() > 128 {
            set.shrink_to(128);
        }
        self.seen_keys_pool.push(set);
    }
}

enum StringSink<'a> {
    Count(&'a mut usize),
    Text(&'a mut String),
}

impl StringSink<'_> {
    fn push_byte(&mut self, byte: u8) {
        match self {
            Self::Count(len) => **len = len.saturating_add(1),
            Self::Text(out) => out.push(char::from(byte)),
        }
    }

    fn push_char(&mut self, ch: char) {
        match self {
            Self::Count(len) => **len = len.saturating_add(ch.len_utf8()),
            Self::Text(out) => out.push(ch),
        }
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

    fn scan_hex4(&mut self) -> ScanResult<u16> {
        let mut value: u16 = 0;
        for _ in 0..4 {
            let b = self
                .next_byte()
                .ok_or_else(|| ScanError::syntax("Invalid JSONL: truncated unicode escape"))?;
            let digit = match b {
                b'0'..=b'9' => u16::from(b - b'0'),
                b'a'..=b'f' => u16::from(b - b'a') + 10,
                b'A'..=b'F' => u16::from(b - b'A') + 10,
                _ => {
                    return Err(ScanError::syntax(
                        "Invalid JSONL: invalid hex digit in unicode escape",
                    ));
                }
            };
            value = (value << 4) | digit;
        }
        Ok(value)
    }

    fn scan_escape(&mut self, sink: &mut StringSink<'_>) -> ScanResult<()> {
        let esc = self
            .next_byte()
            .ok_or_else(|| ScanError::syntax("Invalid JSONL: unterminated string escape"))?;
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
            _ => return Err(ScanError::syntax("Invalid JSONL: invalid escape sequence")),
        };
        if let Some(byte) = simple {
            sink.push_byte(byte);
            return Ok(());
        }
        let unit = self.scan_hex4()?;
        let code_point = if (0xd800..=0xdbff).contains(&unit) {
            if self.next_byte() != Some(b'\\') || self.next_byte() != Some(b'u') {
                return Err(ScanError::syntax("Invalid JSONL: unpaired high surrogate"));
            }
            let low = self.scan_hex4()?;
            if !(0xdc00..=0xdfff).contains(&low) {
                return Err(ScanError::syntax("Invalid JSONL: invalid low surrogate"));
            }
            0x1_0000 + ((u32::from(unit) - 0xd800) << 10) + (u32::from(low) - 0xdc00)
        } else if (0xdc00..=0xdfff).contains(&unit) {
            return Err(ScanError::syntax("Invalid JSONL: unpaired low surrogate"));
        } else {
            u32::from(unit)
        };
        let ch = char::from_u32(code_point)
            .ok_or_else(|| ScanError::syntax("Invalid JSONL: invalid unicode scalar value"))?;
        sink.push_char(ch);
        Ok(())
    }

    fn scan_string(&mut self) -> ScanResult<usize> {
        if self.next_byte() != Some(b'"') {
            return Err(ScanError::syntax("Invalid JSONL: expected '\"'"));
        }
        let mut decoded_len = 0usize;
        while let Some(b) = self.next_byte() {
            match b {
                b'"' => return Ok(decoded_len),
                b'\\' => {
                    let mut sink = StringSink::Count(&mut decoded_len);
                    self.scan_escape(&mut sink)?;
                }
                0x00..=0x1f => {
                    return Err(ScanError::syntax(
                        "Invalid JSONL: unescaped control character in string",
                    ));
                }
                _ => {
                    decoded_len = decoded_len.saturating_add(1);
                }
            }
        }
        Err(ScanError::syntax("Invalid JSONL: unterminated string"))
    }

    fn finish_decode_string(
        &mut self,
        mut out: String,
        max_bytes: Option<usize>,
    ) -> ScanResult<String> {
        let mut chunk_start = self.pos;
        while let Some(b) = self.peek() {
            match b {
                b'"' => {
                    if self.pos > chunk_start {
                        let raw = self.bytes.get(chunk_start..self.pos).unwrap_or_default();
                        out.push_str(utf8_slice_scan(raw)?);
                    }
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    if self.pos > chunk_start {
                        let raw = self.bytes.get(chunk_start..self.pos).unwrap_or_default();
                        out.push_str(utf8_slice_scan(raw)?);
                    }
                    self.pos += 1;
                    let mut sink = StringSink::Text(&mut out);
                    self.scan_escape(&mut sink)?;
                    if let Some(limit) = max_bytes
                        && out.len() > limit
                    {
                        return Err(ScanError::limit(format!(
                            "JSONL object key length exceeds maximum allowed limit of {limit} bytes"
                        )));
                    }
                    chunk_start = self.pos;
                }
                0x00..=0x1f => {
                    return Err(ScanError::syntax(
                        "Invalid JSONL: unescaped control character in string",
                    ));
                }
                _ => {
                    self.pos += 1;
                    if let Some(limit) = max_bytes
                        && out.len().saturating_add(self.pos - chunk_start) > limit
                    {
                        return Err(ScanError::limit(format!(
                            "JSONL object key length exceeds maximum allowed limit of {limit} bytes"
                        )));
                    }
                }
            }
        }
        Err(ScanError::syntax("Invalid JSONL: unterminated string"))
    }

    fn decode_string_cow_limited(&mut self, max_bytes: Option<usize>) -> ScanResult<Cow<'a, str>> {
        if self.next_byte() != Some(b'"') {
            return Err(ScanError::syntax("Invalid JSONL: expected '\"'"));
        }
        let start = self.pos;
        while let Some(b) = self.peek() {
            match b {
                b'"' => {
                    let raw = self.bytes.get(start..self.pos).unwrap_or_default();
                    self.pos += 1;
                    return Ok(Cow::Borrowed(utf8_slice_scan(raw)?));
                }
                b'\\' => {
                    let mut out = String::new();
                    if self.pos > start {
                        let raw = self.bytes.get(start..self.pos).unwrap_or_default();
                        out.push_str(utf8_slice_scan(raw)?);
                    }
                    self.pos += 1;
                    let mut sink = StringSink::Text(&mut out);
                    self.scan_escape(&mut sink)?;
                    if let Some(limit) = max_bytes
                        && out.len() > limit
                    {
                        return Err(ScanError::limit(format!(
                            "JSONL object key length exceeds maximum allowed limit of {limit} bytes"
                        )));
                    }
                    return self.finish_decode_string(out, max_bytes).map(Cow::Owned);
                }
                0x00..=0x1f => {
                    return Err(ScanError::syntax(
                        "Invalid JSONL: unescaped control character in string",
                    ));
                }
                _ => {
                    self.pos += 1;
                    if let Some(limit) = max_bytes
                        && self.pos - start > limit
                    {
                        return Err(ScanError::limit(format!(
                            "JSONL object key length exceeds maximum allowed limit of {limit} bytes"
                        )));
                    }
                }
            }
        }
        Err(ScanError::syntax("Invalid JSONL: unterminated string"))
    }

    fn decode_string_cow(&mut self) -> ScanResult<Cow<'a, str>> {
        self.decode_string_cow_limited(None)
    }

    fn decode_key_cow(&mut self) -> ScanResult<Cow<'a, str>> {
        self.decode_string_cow_limited(Some(MAX_JSONL_KEY_BYTES))
    }

    fn skip_value_span(&mut self, depth: usize) -> ScanResult<&'a [u8]> {
        if depth > MAX_JSONL_DEPTH {
            return Err(ScanError::limit(format!(
                "JSONL nesting depth exceeds maximum allowed depth of {MAX_JSONL_DEPTH}"
            )));
        }
        let first = self
            .skip_ws()
            .ok_or_else(|| ScanError::syntax("Invalid JSONL: unexpected EOF"))?;
        let start = self.pos;
        match first {
            b'{' => {
                let _ = self.next_byte();
                if self.skip_ws() == Some(b'}') {
                    let _ = self.next_byte();
                } else {
                    loop {
                        let _ = self.skip_ws();
                        let _ = self.scan_string()?;
                        if self.skip_ws() != Some(b':') {
                            return Err(ScanError::syntax("Invalid JSONL: expected ':'"));
                        }
                        let _ = self.next_byte();
                        let _ = self.skip_value_span(depth + 1)?;
                        match self.skip_ws() {
                            Some(b',') => {
                                let _ = self.next_byte();
                            }
                            Some(b'}') => {
                                let _ = self.next_byte();
                                break;
                            }
                            _ => {
                                return Err(ScanError::syntax(
                                    "Invalid JSONL: expected ',' or '}'",
                                ));
                            }
                        }
                    }
                }
            }
            b'[' => {
                let _ = self.next_byte();
                if self.skip_ws() == Some(b']') {
                    let _ = self.next_byte();
                } else {
                    loop {
                        let _ = self.skip_value_span(depth + 1)?;
                        match self.skip_ws() {
                            Some(b',') => {
                                let _ = self.next_byte();
                            }
                            Some(b']') => {
                                let _ = self.next_byte();
                                break;
                            }
                            _ => {
                                return Err(ScanError::syntax(
                                    "Invalid JSONL: expected ',' or ']'",
                                ));
                            }
                        }
                    }
                }
            }
            b'"' => {
                let _ = self.scan_string()?;
            }
            b't' => self.scan_literal(b"true")?,
            b'f' => self.scan_literal(b"false")?,
            b'n' => self.scan_literal(b"null")?,
            b'-' | b'0'..=b'9' => self.scan_number()?,
            other => {
                return Err(ScanError::syntax(format!(
                    "Invalid JSONL: unexpected byte 0x{other:02x}"
                )));
            }
        }
        Ok(self.bytes.get(start..self.pos).unwrap_or_default())
    }

    fn check_primitive_terminator(&self) -> ScanResult<()> {
        if let Some(next) = self.peek()
            && !matches!(next, b' ' | b'\t' | b'\n' | b'\r' | b',' | b']' | b'}')
        {
            return Err(ScanError::syntax(
                "Invalid JSONL: unexpected character after primitive",
            ));
        }
        Ok(())
    }

    fn scan_literal(&mut self, expected: &[u8]) -> ScanResult<()> {
        let end = self.pos.saturating_add(expected.len());
        if self.bytes.get(self.pos..end) != Some(expected) {
            return Err(ScanError::syntax("Invalid JSONL: invalid literal"));
        }
        self.pos = end;
        self.check_primitive_terminator()
    }

    fn scan_number(&mut self) -> ScanResult<()> {
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.next_byte() {
            Some(b'0') => {
                if matches!(self.peek(), Some(b'0'..=b'9')) {
                    return Err(ScanError::syntax("Invalid JSONL: leading zero in number"));
                }
            }
            Some(b'1'..=b'9') => {
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(ScanError::syntax("Invalid JSONL: invalid number")),
        }
        if self.peek() == Some(b'.') {
            self.pos += 1;
            if !matches!(self.next_byte(), Some(b'0'..=b'9')) {
                return Err(ScanError::syntax(
                    "Invalid JSONL: invalid fractional number",
                ));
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
                return Err(ScanError::syntax(
                    "Invalid JSONL: invalid exponent in number",
                ));
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        self.check_primitive_terminator()
    }

    fn scan_object_entries(
        &mut self,
        depth: usize,
        path: KeyDigest,
        array_scope: KeyDigest,
        ctx: &mut ScanContext<'a, '_>,
        seen_keys: &mut HashSet<Cow<'a, str>>,
    ) -> ScanResult<()> {
        loop {
            if self.skip_ws() != Some(b'"') {
                return Err(ScanError::syntax("Invalid JSONL: expected object key"));
            }
            ctx.tracker.charge_scanned_entry()?;
            let key_str = self.decode_key_cow()?;
            let key = KeyDigest::from_bytes(key_str.as_bytes());
            if !seen_keys.insert(key_str) {
                return Err(ScanError::syntax("Invalid JSONL: duplicate object key"));
            }
            if self.skip_ws() != Some(b':') {
                return Err(ScanError::syntax("Invalid JSONL: expected ':'"));
            }
            let _ = self.next_byte();
            let val_first = self
                .skip_ws()
                .ok_or_else(|| ScanError::syntax("Invalid JSONL: unexpected EOF"))?;
            let field_class = FieldClass::from_first_byte(val_first);
            ctx.tracker
                .record_key(path, array_scope, key, depth, field_class)?;
            let child_path = path.child_path(key);
            let (val_kind, val_byte_len) =
                self.scan_value(depth + 1, child_path, array_scope, ctx)?;
            ctx.tracker.record_key_value_info(
                path,
                key,
                val_kind,
                val_byte_len > UTF8_VIEW_MAX_INLINE_LEN_USIZE,
            )?;
            match self.skip_ws() {
                Some(b',') => {
                    let _ = self.next_byte();
                }
                Some(b'}') => {
                    let _ = self.next_byte();
                    return Ok(());
                }
                _ => return Err(ScanError::syntax("Invalid JSONL: expected ',' or '}'")),
            }
        }
    }

    fn scan_object(
        &mut self,
        depth: usize,
        path: KeyDigest,
        array_scope: KeyDigest,
        ctx: &mut ScanContext<'a, '_>,
    ) -> ScanResult<()> {
        if depth > MAX_JSONL_DEPTH {
            return Err(ScanError::limit(format!(
                "JSONL nesting depth exceeds maximum allowed depth of {MAX_JSONL_DEPTH}"
            )));
        }
        let _ = self.next_byte(); // '{'
        if self.skip_ws() == Some(b'}') {
            let _ = self.next_byte();
            return Ok(());
        }
        let mut seen_keys = ctx.take_seen_keys();
        let res = self.scan_object_entries(depth, path, array_scope, ctx, &mut seen_keys);
        ctx.return_seen_keys(depth, seen_keys);
        res
    }

    fn scan_array(
        &mut self,
        depth: usize,
        path: KeyDigest,
        ctx: &mut ScanContext<'a, '_>,
    ) -> ScanResult<()> {
        if depth > MAX_JSONL_DEPTH {
            return Err(ScanError::limit(format!(
                "JSONL nesting depth exceeds maximum allowed depth of {MAX_JSONL_DEPTH}"
            )));
        }
        let _ = self.next_byte(); // '['
        let elem_scope = path.child_array_elem();
        if self.skip_ws() == Some(b']') {
            let _ = self.next_byte();
            ctx.tracker
                .record_array_element(elem_scope, depth, FieldClass::Compact, false)?;
            return Ok(());
        }
        loop {
            let elem_first = self
                .skip_ws()
                .ok_or_else(|| ScanError::syntax("Invalid JSONL: unexpected EOF"))?;
            let elem_class = FieldClass::from_first_byte(elem_first);
            ctx.tracker
                .record_array_element(elem_scope, depth, elem_class, true)?;
            let (elem_kind, elem_byte_len) =
                self.scan_value(depth + 1, elem_scope, elem_scope, ctx)?;
            ctx.tracker.record_array_elem_value_info(
                elem_scope,
                elem_kind,
                elem_byte_len > UTF8_VIEW_MAX_INLINE_LEN_USIZE,
            )?;
            match self.skip_ws() {
                Some(b',') => {
                    let _ = self.next_byte();
                }
                Some(b']') => {
                    let _ = self.next_byte();
                    return Ok(());
                }
                _ => return Err(ScanError::syntax("Invalid JSONL: expected ',' or ']'")),
            }
        }
    }

    fn scan_value(
        &mut self,
        depth: usize,
        path: KeyDigest,
        array_scope: KeyDigest,
        ctx: &mut ScanContext<'a, '_>,
    ) -> ScanResult<(u8, usize)> {
        if depth > MAX_JSONL_DEPTH {
            return Err(ScanError::limit(format!(
                "JSONL nesting depth exceeds maximum allowed depth of {MAX_JSONL_DEPTH}"
            )));
        }
        let first = self
            .skip_ws()
            .ok_or_else(|| ScanError::syntax("Invalid JSONL: unexpected EOF"))?;
        let start = self.pos;
        match first {
            b'{' => {
                self.scan_object(depth, path, array_scope, ctx)?;
                Ok((KIND_OBJECT, self.pos.saturating_sub(start)))
            }
            b'[' => {
                self.scan_array(depth, path, ctx)?;
                Ok((KIND_ARRAY, self.pos.saturating_sub(start)))
            }
            b'"' => {
                let decoded_len = self.scan_string()?;
                Ok((KIND_STRING, decoded_len))
            }
            b't' => {
                self.scan_literal(b"true")?;
                Ok((KIND_BOOL, 4))
            }
            b'f' => {
                self.scan_literal(b"false")?;
                Ok((KIND_BOOL, 5))
            }
            b'n' => {
                self.scan_literal(b"null")?;
                Ok((KIND_NULL, 0))
            }
            b'-' | b'0'..=b'9' => {
                self.scan_number()?;
                let raw_len = self.pos.saturating_sub(start);
                let kind = if ctx.tracker.track_undo
                    && raw_len > UTF8_VIEW_MAX_INLINE_LEN_USIZE
                    && self
                        .bytes
                        .get(start..self.pos)
                        .and_then(|raw| std::str::from_utf8(raw).ok())
                        .is_some_and(|raw_str| !is_representable_json_number(raw_str))
                {
                    KIND_STRING
                } else {
                    KIND_NUMBER
                };
                Ok((kind, raw_len))
            }
            other => Err(ScanError::syntax(format!(
                "Invalid JSONL: unexpected byte 0x{other:02x}"
            ))),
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

#[derive(Clone, Copy)]
struct ByteRange {
    start: u32,
    end: u32,
}

impl ByteRange {
    fn from_usize(start: usize, end: usize) -> Result<Self> {
        let start = u32::try_from(start).map_err(|error| {
            Error::io(format!(
                "JSONL byte offset exceeds supported 32-bit range: {error}"
            ))
        })?;
        let end = u32::try_from(end).map_err(|error| {
            Error::io(format!(
                "JSONL byte offset exceeds supported 32-bit range: {error}"
            ))
        })?;
        Ok(Self { start, end })
    }

    fn as_range(self) -> Range<usize> {
        let start = usize::try_from(self.start).unwrap_or(usize::MAX);
        let end = usize::try_from(self.end).unwrap_or(usize::MAX);
        start..end
    }

    fn len(self) -> usize {
        usize::try_from(self.end.saturating_sub(self.start)).unwrap_or(usize::MAX)
    }
}

struct PrevalidatedJsonl {
    valid_ranges: Vec<ByteRange>,
    total_schema_key_bytes: usize,
    total_distinct_keys: usize,
    weighted_schema_nodes: usize,
    weighted_schema_key_bytes: usize,
}

impl PrevalidatedJsonl {
    const fn per_chunk_schema_bytes(&self) -> usize {
        compute_per_chunk_schema_bytes(
            self.weighted_schema_key_bytes,
            self.weighted_schema_nodes,
            self.total_distinct_keys,
        )
    }
}

#[cfg(test)]
fn prevalidate_jsonl_bytes(bytes: &[u8], ignore_errors: bool) -> Result<PrevalidatedJsonl> {
    prevalidate_jsonl_bytes_with_limit(bytes, ignore_errors, DEFAULT_MAX_JSONL_BYTES)
}

fn prevalidate_jsonl_bytes_with_limit(
    bytes: &[u8],
    ignore_errors: bool,
    max_bytes: u64,
) -> Result<PrevalidatedJsonl> {
    let mut valid_ranges = Vec::new();
    let max_rows_for_budget = MAX_JSONL_ROWS.min(
        usize::try_from(max_bytes / (ROW_OVERHEAD_BYTES as u64))
            .unwrap_or(MAX_JSONL_ROWS)
            .max(1),
    );
    let mut tracker = JsonlSchemaTracker::new(ignore_errors, max_bytes);
    let mut seen_keys_pool: Vec<HashSet<Cow<'_, str>>> = Vec::new();
    let root_scope = KeyDigest::new().child_array_elem();
    let body_offset = if bytes.starts_with(UTF8_BOM) {
        UTF8_BOM.len()
    } else {
        0
    };
    let body = bytes.get(body_offset..).unwrap_or_default();
    let mut offset: usize = 0;

    for raw_line in body.split(|&b| b == b'\n') {
        let line_offset = body_offset.saturating_add(offset);
        offset = offset.saturating_add(raw_line.len()).saturating_add(1);
        let Some(rel_start) = raw_line
            .iter()
            .position(|b| !matches!(b, b' ' | b'\t' | b'\r'))
        else {
            continue;
        };
        let rel_end = raw_line
            .iter()
            .rposition(|b| !matches!(b, b' ' | b'\t' | b'\r'))
            .map_or(rel_start, |p| p + 1);
        let trimmed = raw_line.get(rel_start..rel_end).unwrap_or_default();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.first() != Some(&b'{') {
            if ignore_errors {
                continue;
            }
            return Err(Error::io(
                "Invalid JSONL: expected JSON object on each line",
            ));
        }
        if std::str::from_utf8(trimmed).is_err() {
            if ignore_errors {
                continue;
            }
            return Err(Error::io("Invalid JSONL: invalid UTF-8"));
        }

        let snapshot = tracker.begin_line();
        let res = {
            let mut ctx = ScanContext {
                tracker: &mut tracker,
                seen_keys_pool: &mut seen_keys_pool,
            };
            ctx.tracker
                .record_array_element(root_scope, 0, FieldClass::Compact, true)
                .and_then(|()| {
                    let mut scanner = SliceJsonScanner::new(trimmed);
                    scanner.scan_object(0, root_scope, root_scope, &mut ctx)?;
                    if scanner.skip_ws().is_some() {
                        return Err(ScanError::syntax(
                            "Invalid JSONL: unexpected trailing data on line",
                        ));
                    }
                    Ok(())
                })
        };
        match res {
            Ok(()) => {
                if valid_ranges.len() >= max_rows_for_budget {
                    return Err(Error::io(format!(
                        "JSONL row count exceeds memory budget of {max_bytes} bytes"
                    )));
                }
                tracker.commit_line();
                valid_ranges.push(ByteRange::from_usize(
                    line_offset + rel_start,
                    line_offset + rel_end,
                )?);
            }
            Err(err @ ScanError::Limit(_)) => {
                return Err(err.into_driver_error());
            }
            Err(err @ ScanError::Syntax(_)) => {
                if !ignore_errors {
                    return Err(err.into_driver_error());
                }
                tracker.rollback_line(snapshot);
            }
        }
    }
    Ok(PrevalidatedJsonl {
        valid_ranges,
        total_schema_key_bytes: tracker.counters.total_schema_key_bytes,
        total_distinct_keys: tracker.counters.total_distinct_keys,
        weighted_schema_nodes: tracker.counters.weighted_schema_nodes,
        weighted_schema_key_bytes: tracker.counters.weighted_schema_key_bytes,
    })
}

fn utf8_slice_scan(raw: &[u8]) -> ScanResult<&str> {
    std::str::from_utf8(raw)
        .map_err(|error| ScanError::syntax(format!("Invalid JSONL: invalid UTF-8: {error}")))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SchemaInferMode {
    Strict,
    Lenient,
}

enum InferredDtype {
    Null,
    Boolean,
    Int64,
    Int128,
    Float64,
    UnrepresentableNumber,
    Incompatible,
    String,
    List(Box<Self>),
    Struct(InferredStruct),
}

struct InferredStruct {
    fields: Vec<(String, InferredDtype)>,
    index: HashMap<String, usize>,
}

impl InferredStruct {
    fn new() -> Self {
        Self {
            fields: Vec::new(),
            index: HashMap::new(),
        }
    }

    fn field_slot_mut(&mut self, key: Cow<'_, str>) -> Option<&mut InferredDtype> {
        let idx = if let Some(&existing_idx) = self.index.get(key.as_ref()) {
            existing_idx
        } else {
            let new_idx = self.fields.len();
            let owned = key.into_owned();
            self.index.insert(owned.clone(), new_idx);
            self.fields.push((owned, InferredDtype::Null));
            new_idx
        };
        self.fields.get_mut(idx).map(|(_, dtype)| dtype)
    }

    fn into_polars_fields(self) -> ScanResult<Vec<Field>> {
        self.fields
            .into_iter()
            .map(|(name, dtype)| Ok(Field::new(name.into(), dtype.into_polars_dtype()?)))
            .collect()
    }

    fn into_polars_schema(self) -> ScanResult<Schema> {
        Ok(Schema::from_iter(self.into_polars_fields()?))
    }
}

impl InferredDtype {
    fn into_polars_dtype(self) -> ScanResult<DataType> {
        match self {
            Self::Null => Ok(DataType::Null),
            Self::Boolean => Ok(DataType::Boolean),
            Self::Int64 => Ok(DataType::Int64),
            Self::Int128 => Ok(DataType::Int128),
            Self::Float64 => Ok(DataType::Float64),
            Self::UnrepresentableNumber => Err(ScanError::syntax(
                "Invalid JSONL: numeric value is outside supported finite f64 range",
            )),
            Self::Incompatible => Err(ScanError::syntax(
                "Invalid JSONL: failed to determine supertype of incompatible values",
            )),
            Self::String => Ok(DataType::String),
            Self::List(inner) => Ok(DataType::List(Box::new(inner.into_polars_dtype()?))),
            Self::Struct(acc) => Ok(DataType::Struct(acc.into_polars_fields()?)),
        }
    }
}

fn merge_json_object_into(
    scanner: &mut SliceJsonScanner<'_>,
    acc: &mut InferredStruct,
    depth: usize,
    mode: SchemaInferMode,
) -> ScanResult<()> {
    if depth > MAX_JSONL_DEPTH {
        return Err(ScanError::limit(format!(
            "JSONL nesting depth exceeds maximum allowed depth of {MAX_JSONL_DEPTH}"
        )));
    }
    if scanner.skip_ws() != Some(b'{') {
        return Err(ScanError::syntax("Invalid JSONL: expected '{'"));
    }
    let _ = scanner.next_byte();
    if scanner.skip_ws() == Some(b'}') {
        let _ = scanner.next_byte();
        return Ok(());
    }
    loop {
        if scanner.skip_ws() != Some(b'"') {
            return Err(ScanError::syntax("Invalid JSONL: expected object key"));
        }
        let key = scanner.decode_string_cow()?;
        if scanner.skip_ws() != Some(b':') {
            return Err(ScanError::syntax("Invalid JSONL: expected ':'"));
        }
        let _ = scanner.next_byte();
        if let Some(slot) = acc.field_slot_mut(key) {
            merge_json_value_into(scanner, slot, depth + 1, mode)?;
        }
        match scanner.skip_ws() {
            Some(b',') => {
                let _ = scanner.next_byte();
            }
            Some(b'}') => {
                let _ = scanner.next_byte();
                return Ok(());
            }
            _ => return Err(ScanError::syntax("Invalid JSONL: expected ',' or '}'")),
        }
    }
}

fn merge_json_array_into(
    scanner: &mut SliceJsonScanner<'_>,
    elem_slot: &mut InferredDtype,
    depth: usize,
    mode: SchemaInferMode,
) -> ScanResult<()> {
    let _ = scanner.next_byte();
    if scanner.skip_ws() == Some(b']') {
        let _ = scanner.next_byte();
        return Ok(());
    }
    loop {
        merge_json_value_into(scanner, elem_slot, depth + 1, mode)?;
        match scanner.skip_ws() {
            Some(b',') => {
                let _ = scanner.next_byte();
            }
            Some(b']') => {
                let _ = scanner.next_byte();
                return Ok(());
            }
            _ => return Err(ScanError::syntax("Invalid JSONL: expected ',' or ']'")),
        }
    }
}

fn is_representable_json_number(raw_str: &str) -> bool {
    raw_str.parse::<i64>().is_ok()
        || raw_str.parse::<i128>().is_ok()
        || raw_str.parse::<u128>().is_ok()
        || (raw_str.parse::<f64>().is_ok_and(f64::is_finite) && is_simd_json_float_token(raw_str))
}

fn merge_json_number_into(raw_str: &str, slot: &mut InferredDtype, mode: SchemaInferMode) {
    let num_dtype = if raw_str.parse::<i64>().is_ok() {
        InferredDtype::Int64
    } else if raw_str.parse::<i128>().is_ok() || raw_str.parse::<u128>().is_ok() {
        InferredDtype::Int128
    } else if raw_str.parse::<f64>().is_ok_and(f64::is_finite) && is_simd_json_float_token(raw_str)
    {
        InferredDtype::Float64
    } else if mode == SchemaInferMode::Lenient {
        *slot = InferredDtype::String;
        return;
    } else {
        InferredDtype::UnrepresentableNumber
    };

    match slot {
        InferredDtype::Null | InferredDtype::Boolean => {
            *slot = num_dtype;
        }
        InferredDtype::Int64 => {
            if matches!(
                num_dtype,
                InferredDtype::Int128
                    | InferredDtype::Float64
                    | InferredDtype::UnrepresentableNumber
            ) {
                *slot = num_dtype;
            }
        }
        InferredDtype::Int128 => {
            if matches!(
                num_dtype,
                InferredDtype::Float64 | InferredDtype::UnrepresentableNumber
            ) {
                *slot = num_dtype;
            }
        }
        InferredDtype::Float64 => {
            if matches!(num_dtype, InferredDtype::UnrepresentableNumber) {
                *slot = num_dtype;
            }
        }
        InferredDtype::UnrepresentableNumber
        | InferredDtype::Incompatible
        | InferredDtype::String => {}
        InferredDtype::List(_) | InferredDtype::Struct(_) => {
            *slot = if mode == SchemaInferMode::Lenient {
                InferredDtype::String
            } else {
                InferredDtype::Incompatible
            };
        }
    }
}

fn merge_json_value_into(
    scanner: &mut SliceJsonScanner<'_>,
    slot: &mut InferredDtype,
    depth: usize,
    mode: SchemaInferMode,
) -> ScanResult<()> {
    if depth > MAX_JSONL_DEPTH {
        return Err(ScanError::limit(format!(
            "JSONL nesting depth exceeds maximum allowed depth of {MAX_JSONL_DEPTH}"
        )));
    }
    let first = scanner
        .skip_ws()
        .ok_or_else(|| ScanError::syntax("Invalid JSONL: unexpected EOF"))?;

    if first == b'n' {
        return scanner.scan_literal(b"null");
    }

    if matches!(slot, InferredDtype::String) {
        let _ = scanner.skip_value_span(depth)?;
        return Ok(());
    }

    if matches!(slot, InferredDtype::Incompatible) {
        if first == b'"' {
            let _ = scanner.scan_string()?;
            *slot = InferredDtype::String;
        } else {
            let _ = scanner.skip_value_span(depth)?;
        }
        return Ok(());
    }

    match first {
        b'"' => {
            let _ = scanner.scan_string()?;
            *slot = InferredDtype::String;
            Ok(())
        }
        b'{' => {
            if matches!(slot, InferredDtype::Null) {
                *slot = InferredDtype::Struct(InferredStruct::new());
            }
            if let InferredDtype::Struct(acc) = slot {
                merge_json_object_into(scanner, acc, depth, mode)
            } else {
                let _ = scanner.skip_value_span(depth)?;
                *slot = if mode == SchemaInferMode::Lenient {
                    InferredDtype::String
                } else {
                    InferredDtype::Incompatible
                };
                Ok(())
            }
        }
        b'[' => {
            if matches!(slot, InferredDtype::Null) {
                *slot = InferredDtype::List(Box::new(InferredDtype::Null));
            }
            if let InferredDtype::List(inner) = slot {
                merge_json_array_into(scanner, inner, depth, mode)
            } else {
                let _ = scanner.skip_value_span(depth)?;
                *slot = if mode == SchemaInferMode::Lenient {
                    InferredDtype::String
                } else {
                    InferredDtype::Incompatible
                };
                Ok(())
            }
        }
        b't' | b'f' => {
            scanner.scan_literal(if first == b't' { b"true" } else { b"false" })?;
            match slot {
                InferredDtype::Null => *slot = InferredDtype::Boolean,
                InferredDtype::Boolean
                | InferredDtype::Int64
                | InferredDtype::Int128
                | InferredDtype::Float64
                | InferredDtype::UnrepresentableNumber
                | InferredDtype::Incompatible
                | InferredDtype::String => {}
                InferredDtype::List(_) | InferredDtype::Struct(_) => {
                    *slot = if mode == SchemaInferMode::Lenient {
                        InferredDtype::String
                    } else {
                        InferredDtype::Incompatible
                    };
                }
            }
            Ok(())
        }
        b'-' | b'0'..=b'9' => {
            let raw = scanner.skip_value_span(depth)?;
            let raw_str = utf8_slice_scan(raw)?;
            merge_json_number_into(raw_str, slot, mode);
            Ok(())
        }
        other => Err(ScanError::syntax(format!(
            "Invalid JSONL: unexpected byte 0x{other:02x}"
        ))),
    }
}

fn infer_incremental_schema(
    bytes: &[u8],
    sample_ranges: &[ByteRange],
    mode: SchemaInferMode,
) -> Result<Schema> {
    let mut root = InferredStruct::new();
    for &range in sample_ranges {
        let line = bytes.get(range.as_range()).unwrap_or_default();
        let mut scanner = SliceJsonScanner::new(line);
        merge_json_object_into(&mut scanner, &mut root, 0, mode)
            .map_err(ScanError::into_driver_error)?;
    }
    root.into_polars_schema()
        .map_err(ScanError::into_driver_error)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CoerceMode {
    Strict,
    Lenient,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum StrictValidation {
    Clean,
    NeedsStringify,
}

enum CoerceType {
    Null,
    Other,
    Boolean,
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
    List(Box<Self>),
    Struct(HashMap<String, Self>),
}

impl CoerceType {
    fn from_dtype(dtype: &DataType) -> Self {
        match dtype {
            DataType::Null => Self::Null,
            DataType::Boolean => Self::Boolean,
            DataType::Int8 => Self::Int8,
            DataType::Int16 => Self::Int16,
            DataType::Int32 => Self::Int32,
            DataType::Int64 => Self::Int64,
            DataType::Int128 => Self::Int128,
            DataType::UInt8 => Self::UInt8,
            DataType::UInt16 => Self::UInt16,
            DataType::UInt32 => Self::UInt32,
            DataType::UInt64 => Self::UInt64,
            DataType::UInt128 => Self::UInt128,
            DataType::Float32 => Self::Float32,
            DataType::Float64 => Self::Float64,
            DataType::String => Self::String,
            DataType::List(inner) => Self::List(Box::new(Self::from_dtype(inner))),
            DataType::Struct(fields) => {
                let map = fields
                    .iter()
                    .map(|f| (f.name.to_string(), Self::from_dtype(&f.dtype)))
                    .collect();
                Self::Struct(map)
            }
            _ => Self::Other,
        }
    }

    fn from_schema(schema: &Schema) -> Self {
        let map = schema
            .iter()
            .map(|(name, dtype)| (name.to_string(), Self::from_dtype(dtype)))
            .collect();
        Self::Struct(map)
    }

    fn matches_number(&self, raw_str: &str) -> bool {
        match self {
            Self::Int8 => raw_str.parse::<i8>().is_ok(),
            Self::Int16 => raw_str.parse::<i16>().is_ok(),
            Self::Int32 => raw_str.parse::<i32>().is_ok(),
            Self::Int64 => raw_str.parse::<i64>().is_ok(),
            Self::Int128 => raw_str.parse::<i128>().is_ok(),
            Self::UInt8 => raw_str.parse::<u8>().is_ok(),
            Self::UInt16 => raw_str.parse::<u16>().is_ok(),
            Self::UInt32 => raw_str.parse::<u32>().is_ok(),
            Self::UInt64 => raw_str.parse::<u64>().is_ok(),
            Self::UInt128 => raw_str.parse::<u128>().is_ok(),
            Self::Float32 => {
                raw_str.parse::<f32>().is_ok_and(f32::is_finite)
                    && is_simd_json_float_token(raw_str)
            }
            Self::Float64 => {
                raw_str.parse::<f64>().is_ok_and(f64::is_finite)
                    && is_simd_json_float_token(raw_str)
            }
            _ => false,
        }
    }
}

fn has_safe_simd_json_exponent(raw_str: &str) -> bool {
    let Some(exp_pos) = raw_str.find(['e', 'E']) else {
        return true;
    };
    let exp_str = raw_str.get(exp_pos + 1..).unwrap_or_default();
    let exp_unsigned = exp_str.strip_prefix(['+', '-']).unwrap_or(exp_str);
    if exp_unsigned.is_empty() || !exp_unsigned.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let exp_digits = exp_unsigned.trim_start_matches('0');
    if exp_digits.is_empty() {
        return true;
    }
    exp_digits.len() <= 5
        && exp_digits
            .parse::<i32>()
            .is_ok_and(|exp| exp <= MAX_SIMD_JSON_FLOAT_EXPONENT)
}

fn is_simd_json_float_token(raw_str: &str) -> bool {
    has_safe_simd_json_exponent(raw_str)
        && (raw_str.contains(['.', 'e', 'E'])
            || raw_str.parse::<i128>().is_ok()
            || raw_str.parse::<u128>().is_ok())
}

fn validate_json_list_strict(
    scanner: &mut SliceJsonScanner<'_>,
    inner: &CoerceType,
    depth: usize,
    needs_stringify: &mut bool,
) -> ScanResult<()> {
    let _ = scanner.next_byte();
    if scanner.skip_ws() == Some(b']') {
        let _ = scanner.next_byte();
        return Ok(());
    }
    loop {
        validate_json_value_strict(scanner, inner, depth + 1, needs_stringify)?;
        match scanner.skip_ws() {
            Some(b',') => {
                let _ = scanner.next_byte();
            }
            Some(b']') => {
                let _ = scanner.next_byte();
                return Ok(());
            }
            _ => return Err(ScanError::syntax("Invalid JSONL: expected ',' or ']'")),
        }
    }
}

fn validate_json_object_strict(
    scanner: &mut SliceJsonScanner<'_>,
    fields: &HashMap<String, CoerceType>,
    depth: usize,
    needs_stringify: &mut bool,
) -> ScanResult<()> {
    let _ = scanner.next_byte();
    if scanner.skip_ws() == Some(b'}') {
        let _ = scanner.next_byte();
        return Ok(());
    }
    loop {
        if scanner.skip_ws() != Some(b'"') {
            return Err(ScanError::syntax("Invalid JSONL: expected object key"));
        }
        let key = scanner.decode_string_cow()?;
        if scanner.skip_ws() != Some(b':') {
            return Err(ScanError::syntax("Invalid JSONL: expected ':'"));
        }
        let _ = scanner.next_byte();
        if let Some(field_target) = fields.get(key.as_ref()) {
            validate_json_value_strict(scanner, field_target, depth + 1, needs_stringify)?;
        } else {
            let _ = scanner.skip_value_span(depth + 1)?;
            *needs_stringify = true;
        }
        match scanner.skip_ws() {
            Some(b',') => {
                let _ = scanner.next_byte();
            }
            Some(b'}') => {
                let _ = scanner.next_byte();
                return Ok(());
            }
            _ => return Err(ScanError::syntax("Invalid JSONL: expected ',' or '}'")),
        }
    }
}

fn validate_json_value_strict(
    scanner: &mut SliceJsonScanner<'_>,
    target: &CoerceType,
    depth: usize,
    needs_stringify: &mut bool,
) -> ScanResult<()> {
    if depth > MAX_JSONL_DEPTH {
        return Err(ScanError::limit(format!(
            "JSONL nesting depth exceeds maximum allowed depth of {MAX_JSONL_DEPTH}"
        )));
    }
    let first = scanner
        .skip_ws()
        .ok_or_else(|| ScanError::syntax("Invalid JSONL: unexpected EOF"))?;

    if first == b'n' {
        return scanner.scan_literal(b"null");
    }

    match target {
        CoerceType::Null => Err(ScanError::syntax(
            "Invalid JSONL: unexpected non-null value for Null column",
        )),
        CoerceType::Other => {
            let _ = scanner.skip_value_span(depth)?;
            Ok(())
        }
        CoerceType::Boolean => {
            if matches!(first, b't' | b'f') {
                let _ = scanner.skip_value_span(depth)?;
                Ok(())
            } else {
                Err(ScanError::syntax("Invalid JSONL: expected boolean value"))
            }
        }
        CoerceType::Int8
        | CoerceType::Int16
        | CoerceType::Int32
        | CoerceType::Int64
        | CoerceType::Int128
        | CoerceType::UInt8
        | CoerceType::UInt16
        | CoerceType::UInt32
        | CoerceType::UInt64
        | CoerceType::UInt128
        | CoerceType::Float32
        | CoerceType::Float64 => {
            if !matches!(first, b'-' | b'0'..=b'9') {
                return Err(ScanError::syntax("Invalid JSONL: expected numeric value"));
            }
            let raw = scanner.skip_value_span(depth)?;
            let raw_str = utf8_slice_scan(raw)?;
            if target.matches_number(raw_str) {
                Ok(())
            } else {
                Err(ScanError::syntax(format!(
                    "Invalid JSONL: numeric value '{raw_str}' does not match target type"
                )))
            }
        }
        CoerceType::String => {
            let _ = scanner.skip_value_span(depth)?;
            if first != b'"' {
                *needs_stringify = true;
            }
            Ok(())
        }
        CoerceType::List(inner) => {
            if first == b'[' {
                validate_json_list_strict(scanner, inner, depth, needs_stringify)
            } else {
                Err(ScanError::syntax("Invalid JSONL: expected array value"))
            }
        }
        CoerceType::Struct(fields) => {
            if first == b'{' {
                validate_json_object_strict(scanner, fields, depth, needs_stringify)
            } else {
                Err(ScanError::syntax("Invalid JSONL: expected object value"))
            }
        }
    }
}

fn validate_jsonl_rows_strict_with_target(
    bytes: &[u8],
    ranges: &[ByteRange],
    root_target: &CoerceType,
) -> Result<StrictValidation> {
    let mut needs_stringify = false;
    for &range in ranges {
        let line = bytes.get(range.as_range()).unwrap_or_default();
        let mut scanner = SliceJsonScanner::new(line);
        validate_json_value_strict(&mut scanner, root_target, 0, &mut needs_stringify)
            .map_err(ScanError::into_driver_error)?;
    }
    Ok(if needs_stringify {
        StrictValidation::NeedsStringify
    } else {
        StrictValidation::Clean
    })
}

const fn hex_nibble(n: u8) -> u8 {
    match n & 0x0f {
        0..=9 => b'0' + (n & 0x0f),
        other => b'a' + (other - 10),
    }
}

fn write_json_escaped_string(out: &mut Vec<u8>, raw: &[u8]) {
    out.push(b'"');
    for &b in raw {
        match b {
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            0x00..=0x1f => {
                out.extend_from_slice(b"\\u00");
                out.push(hex_nibble(b >> 4));
                out.push(hex_nibble(b));
            }
            _ => out.push(b),
        }
    }
    out.push(b'"');
}

fn coerce_json_list(
    scanner: &mut SliceJsonScanner<'_>,
    inner: &CoerceType,
    depth: usize,
    out: &mut Vec<u8>,
    max_output_bytes: usize,
    mode: CoerceMode,
) -> ScanResult<()> {
    let _ = scanner.next_byte();
    out.push(b'[');
    if scanner.skip_ws() == Some(b']') {
        let _ = scanner.next_byte();
    } else {
        let mut wrote_any = false;
        loop {
            if wrote_any {
                out.push(b',');
            }
            coerce_json_value(scanner, inner, depth + 1, out, max_output_bytes, mode)?;
            wrote_any = true;
            match scanner.skip_ws() {
                Some(b',') => {
                    let _ = scanner.next_byte();
                }
                Some(b']') => {
                    let _ = scanner.next_byte();
                    break;
                }
                _ => return Err(ScanError::syntax("Invalid JSONL: expected ',' or ']'")),
            }
        }
    }
    out.push(b']');
    Ok(())
}

fn coerce_json_object(
    scanner: &mut SliceJsonScanner<'_>,
    fields: &HashMap<String, CoerceType>,
    depth: usize,
    out: &mut Vec<u8>,
    max_output_bytes: usize,
    mode: CoerceMode,
) -> ScanResult<()> {
    let _ = scanner.next_byte();
    out.push(b'{');
    if scanner.skip_ws() == Some(b'}') {
        let _ = scanner.next_byte();
    } else {
        let mut wrote_any = false;
        loop {
            if scanner.skip_ws() != Some(b'"') {
                return Err(ScanError::syntax("Invalid JSONL: expected object key"));
            }
            let key = scanner.decode_string_cow()?;
            if scanner.skip_ws() != Some(b':') {
                return Err(ScanError::syntax("Invalid JSONL: expected ':'"));
            }
            let _ = scanner.next_byte();
            if let Some(field_target) = fields.get(key.as_ref()) {
                if wrote_any {
                    out.push(b',');
                }
                write_json_escaped_string(out, key.as_bytes());
                out.push(b':');
                coerce_json_value(
                    scanner,
                    field_target,
                    depth + 1,
                    out,
                    max_output_bytes,
                    mode,
                )?;
                wrote_any = true;
            } else {
                let _ = scanner.skip_value_span(depth + 1)?;
            }
            match scanner.skip_ws() {
                Some(b',') => {
                    let _ = scanner.next_byte();
                }
                Some(b'}') => {
                    let _ = scanner.next_byte();
                    break;
                }
                _ => return Err(ScanError::syntax("Invalid JSONL: expected ',' or '}'")),
            }
        }
    }
    out.push(b'}');
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "coerces every JSON value kind for both strict stringify-only and lenient modes"
)]
fn coerce_json_value(
    scanner: &mut SliceJsonScanner<'_>,
    target: &CoerceType,
    depth: usize,
    out: &mut Vec<u8>,
    max_output_bytes: usize,
    mode: CoerceMode,
) -> ScanResult<()> {
    if depth > MAX_JSONL_DEPTH {
        return Err(ScanError::limit(format!(
            "JSONL nesting depth exceeds maximum allowed depth of {MAX_JSONL_DEPTH}"
        )));
    }
    let first = scanner
        .skip_ws()
        .ok_or_else(|| ScanError::syntax("Invalid JSONL: unexpected EOF"))?;

    if first == b'n' {
        scanner.scan_literal(b"null")?;
        out.extend_from_slice(b"null");
        return check_coerced_size(out.len(), max_output_bytes);
    }

    let strict = mode == CoerceMode::Strict;
    match target {
        CoerceType::Null => {
            if strict {
                return Err(ScanError::syntax(
                    "Invalid JSONL: unexpected non-null value for Null column",
                ));
            }
            let _ = scanner.skip_value_span(depth)?;
            out.extend_from_slice(b"null");
        }
        CoerceType::Other => {
            let raw = scanner.skip_value_span(depth)?;
            if strict {
                out.extend_from_slice(raw);
            } else {
                out.extend_from_slice(b"null");
            }
        }
        CoerceType::Boolean => {
            let raw = scanner.skip_value_span(depth)?;
            if matches!(first, b't' | b'f') {
                out.extend_from_slice(raw);
            } else if strict {
                return Err(ScanError::syntax("Invalid JSONL: expected boolean value"));
            } else {
                out.extend_from_slice(b"null");
            }
        }
        CoerceType::Int8
        | CoerceType::Int16
        | CoerceType::Int32
        | CoerceType::Int64
        | CoerceType::Int128
        | CoerceType::UInt8
        | CoerceType::UInt16
        | CoerceType::UInt32
        | CoerceType::UInt64
        | CoerceType::UInt128
        | CoerceType::Float32
        | CoerceType::Float64 => {
            let raw = scanner.skip_value_span(depth)?;
            if matches!(first, b'-' | b'0'..=b'9') {
                let raw_str = utf8_slice_scan(raw)?;
                if target.matches_number(raw_str) {
                    out.extend_from_slice(raw);
                } else if strict {
                    return Err(ScanError::syntax(format!(
                        "Invalid JSONL: numeric value '{raw_str}' does not match target type"
                    )));
                } else {
                    out.extend_from_slice(b"null");
                }
            } else if strict {
                return Err(ScanError::syntax("Invalid JSONL: expected numeric value"));
            } else {
                out.extend_from_slice(b"null");
            }
        }
        CoerceType::String => {
            let raw = scanner.skip_value_span(depth)?;
            if first == b'"' {
                out.extend_from_slice(raw);
            } else {
                write_json_escaped_string(out, raw);
            }
        }
        CoerceType::List(inner) => {
            if first == b'[' {
                coerce_json_list(scanner, inner, depth, out, max_output_bytes, mode)?;
            } else if strict {
                return Err(ScanError::syntax("Invalid JSONL: expected array value"));
            } else {
                let _ = scanner.skip_value_span(depth)?;
                out.extend_from_slice(b"null");
            }
        }
        CoerceType::Struct(fields) => {
            if first == b'{' {
                coerce_json_object(scanner, fields, depth, out, max_output_bytes, mode)?;
            } else if strict {
                return Err(ScanError::syntax("Invalid JSONL: expected object value"));
            } else {
                let _ = scanner.skip_value_span(depth)?;
                out.extend_from_slice(b"null");
            }
        }
    }
    check_coerced_size(out.len(), max_output_bytes)
}

fn check_coerced_size(len: usize, max_output_bytes: usize) -> ScanResult<()> {
    if len > max_output_bytes {
        return Err(ScanError::limit(format!(
            "Coerced JSONL payload ({len} bytes) exceeds maximum allowed limit of {max_output_bytes} bytes"
        )));
    }
    Ok(())
}

fn coerce_jsonl_to_json_array_with_target(
    bytes: &[u8],
    ranges: &[ByteRange],
    root_target: &CoerceType,
    max_output_bytes: usize,
    mode: CoerceMode,
) -> ScanResult<Vec<u8>> {
    let payload_bytes: usize = ranges.iter().map(|range| range.len()).sum();
    let initial_cap = payload_bytes
        .saturating_add(ranges.len().saturating_add(2))
        .min(max_output_bytes)
        .min(16 * 1024 * 1024);
    let mut out = Vec::with_capacity(initial_cap);
    out.push(b'[');
    for (idx, &range) in ranges.iter().enumerate() {
        if idx > 0 {
            out.push(b',');
        }
        let line = bytes.get(range.as_range()).unwrap_or_default();
        let mut scanner = SliceJsonScanner::new(line);
        coerce_json_value(
            &mut scanner,
            root_target,
            0,
            &mut out,
            max_output_bytes,
            mode,
        )?;
    }
    out.push(b']');
    check_coerced_size(out.len(), max_output_bytes)?;
    Ok(out)
}

fn assemble_json_array_bytes(bytes: &[u8], valid_ranges: &[ByteRange]) -> Vec<u8> {
    let payload_bytes: usize = valid_ranges.iter().map(|range| range.len()).sum();
    let total_len = payload_bytes
        .saturating_add(valid_ranges.len().saturating_sub(1))
        .saturating_add(2);
    let mut array_bytes = Vec::with_capacity(total_len);
    array_bytes.push(b'[');
    for (idx, &range) in valid_ranges.iter().enumerate() {
        if idx > 0 {
            array_bytes.push(b',');
        }
        array_bytes.extend_from_slice(bytes.get(range.as_range()).unwrap_or_default());
    }
    array_bytes.push(b']');
    array_bytes
}

#[derive(Clone, Copy)]
struct JsonlBatchBudget {
    max_batch_bytes: usize,
    max_batch_rows: usize,
    max_bytes: u64,
    coerced_limit: usize,
    per_chunk_schema_bytes: usize,
}

impl JsonlBatchBudget {
    fn from_prevalidated(max_bytes: u64, prevalidated: &PrevalidatedJsonl) -> Self {
        let max_batch_bytes = usize::try_from(max_bytes / 128)
            .unwrap_or(usize::MAX)
            .clamp(4 * 1024, 512 * 1024);
        let row_cap_by_budget = usize::try_from(max_bytes / 1024)
            .unwrap_or(usize::MAX)
            .clamp(1, 8_192);
        let estimated_bytes_per_row = prevalidated
            .total_distinct_keys
            .max(1)
            .saturating_mul(UTF8_VIEW_SLOT_BYTES * 2);
        let row_cap_by_keys = usize::try_from(max_bytes)
            .unwrap_or(usize::MAX)
            .checked_div(estimated_bytes_per_row)
            .unwrap_or(1)
            .clamp(1, 8_192);
        let max_batch_rows = row_cap_by_budget.min(row_cap_by_keys).max(1);
        let max_bytes_usize = usize::try_from(max_bytes).unwrap_or(usize::MAX);
        let coerced_limit = max_bytes_usize.saturating_mul(2).saturating_add(64 * 1024);
        Self {
            max_batch_bytes,
            max_batch_rows,
            max_bytes,
            coerced_limit,
            per_chunk_schema_bytes: prevalidated.per_chunk_schema_bytes(),
        }
    }
}

type ArrowStructArray = <StructType as PolarsDataType>::Array;
type ArrowUtf8ViewArray = <StringType as PolarsDataType>::Array;
type ArrowBinaryViewArray = <BinaryType as PolarsDataType>::Array;

fn dtype_contains_binview(dtype: &DataType) -> bool {
    match dtype {
        DataType::String | DataType::Binary => true,
        DataType::List(inner) => dtype_contains_binview(inner),
        DataType::Struct(fields) => fields.iter().any(|f| dtype_contains_binview(&f.dtype)),
        _ => false,
    }
}

fn compact_utf8view_chunk(array: &ArrayRef, force_single_buffer: bool) -> Result<Option<ArrayRef>> {
    let Some(binview) = array.as_any().downcast_ref::<ArrowUtf8ViewArray>() else {
        return Ok(None);
    };
    let src_buffers = binview.data_buffers().as_slice();
    if src_buffers.is_empty() {
        return Ok(None);
    }
    let views = binview.views().as_slice();
    let validity = array.validity();
    let mut exact_out_of_line_bytes = 0usize;
    for (idx, view) in views.iter().enumerate() {
        if validity.is_none_or(|bitmap| bitmap.get_bit(idx))
            && view.length > UTF8_VIEW_MAX_INLINE_LEN
        {
            exact_out_of_line_bytes = exact_out_of_line_bytes
                .saturating_add(usize::try_from(view.length).unwrap_or(usize::MAX));
        }
    }
    if src_buffers.len() == 1
        && src_buffers
            .first()
            .is_some_and(|buf| buf.len() == exact_out_of_line_bytes)
        && (!force_single_buffer || exact_out_of_line_bytes >= UTF8_VIEW_BLOCK_SIZE)
    {
        return Ok(None);
    }

    let mut out_views = Vec::with_capacity(views.len());
    let mut out_buffers = Vec::new();
    let mut cur_buf = if exact_out_of_line_bytes > 0 {
        Vec::with_capacity(exact_out_of_line_bytes.min(UTF8_VIEW_MAX_BUFFER_BYTES))
    } else {
        Vec::new()
    };
    let mut remaining_bytes = exact_out_of_line_bytes;

    for (idx, raw_view) in views.iter().enumerate() {
        if !validity.is_none_or(|bitmap| bitmap.get_bit(idx)) {
            let mut null_view = *raw_view;
            null_view.length = 0;
            null_view.prefix = 0;
            null_view.buffer_idx = 0;
            null_view.offset = 0;
            out_views.push(null_view);
            continue;
        }
        if raw_view.length <= UTF8_VIEW_MAX_INLINE_LEN {
            out_views.push(*raw_view);
            continue;
        }
        let buf_idx = usize::try_from(raw_view.buffer_idx)
            .map_err(|error| Error::io(format!("Invalid Utf8View buffer index: {error}")))?;
        let offset = usize::try_from(raw_view.offset)
            .map_err(|error| Error::io(format!("Invalid Utf8View buffer offset: {error}")))?;
        let len = usize::try_from(raw_view.length)
            .map_err(|error| Error::io(format!("Invalid Utf8View length: {error}")))?;
        let slice = src_buffers
            .get(buf_idx)
            .and_then(|buf| buf.as_slice().get(offset..offset.saturating_add(len)))
            .ok_or_else(|| Error::io("Invalid Utf8View buffer slice"))?;
        if cur_buf.len().saturating_add(len) > UTF8_VIEW_MAX_BUFFER_BYTES {
            cur_buf.shrink_to_fit();
            let next_cap = remaining_bytes.min(UTF8_VIEW_MAX_BUFFER_BYTES);
            out_buffers.push(std::mem::replace(&mut cur_buf, Vec::with_capacity(next_cap)).into());
        }
        let new_buffer_idx = u32::try_from(out_buffers.len())
            .map_err(|error| Error::io(format!("Utf8View buffer index overflow: {error}")))?;
        let new_offset = u32::try_from(cur_buf.len())
            .map_err(|error| Error::io(format!("Utf8View buffer offset overflow: {error}")))?;
        cur_buf.extend_from_slice(slice);
        remaining_bytes = remaining_bytes.saturating_sub(len);
        let mut updated = *raw_view;
        updated.buffer_idx = new_buffer_idx;
        updated.offset = new_offset;
        out_views.push(updated);
    }

    if !cur_buf.is_empty() {
        cur_buf.shrink_to_fit();
        out_buffers.push(cur_buf.into());
    }

    let compacted = ArrowUtf8ViewArray::try_new(
        ArrowDataType::Utf8View,
        out_views.into(),
        out_buffers.into(),
        validity.cloned(),
    )
    .map_err(|error| Error::io(error.to_string()))?;
    Ok(Some(Box::new(compacted)))
}

fn compact_binaryview_chunk(
    array: &ArrayRef,
    force_single_buffer: bool,
) -> Result<Option<ArrayRef>> {
    let Some(binview) = array.as_any().downcast_ref::<ArrowBinaryViewArray>() else {
        return Ok(None);
    };
    let src_buffers = binview.data_buffers().as_slice();
    if src_buffers.is_empty() {
        return Ok(None);
    }
    let views = binview.views().as_slice();
    let validity = array.validity();
    let mut exact_out_of_line_bytes = 0usize;
    for (idx, view) in views.iter().enumerate() {
        if validity.is_none_or(|bitmap| bitmap.get_bit(idx))
            && view.length > UTF8_VIEW_MAX_INLINE_LEN
        {
            exact_out_of_line_bytes = exact_out_of_line_bytes
                .saturating_add(usize::try_from(view.length).unwrap_or(usize::MAX));
        }
    }
    if src_buffers.len() == 1
        && src_buffers
            .first()
            .is_some_and(|buf| buf.len() == exact_out_of_line_bytes)
        && (!force_single_buffer || exact_out_of_line_bytes >= UTF8_VIEW_BLOCK_SIZE)
    {
        return Ok(None);
    }

    let mut out_views = Vec::with_capacity(views.len());
    let mut out_buffers = Vec::new();
    let mut cur_buf = if exact_out_of_line_bytes > 0 {
        Vec::with_capacity(exact_out_of_line_bytes.min(UTF8_VIEW_MAX_BUFFER_BYTES))
    } else {
        Vec::new()
    };
    let mut remaining_bytes = exact_out_of_line_bytes;

    for (idx, raw_view) in views.iter().enumerate() {
        if !validity.is_none_or(|bitmap| bitmap.get_bit(idx)) {
            let mut null_view = *raw_view;
            null_view.length = 0;
            null_view.prefix = 0;
            null_view.buffer_idx = 0;
            null_view.offset = 0;
            out_views.push(null_view);
            continue;
        }
        if raw_view.length <= UTF8_VIEW_MAX_INLINE_LEN {
            out_views.push(*raw_view);
            continue;
        }
        let buf_idx = usize::try_from(raw_view.buffer_idx)
            .map_err(|error| Error::io(format!("Invalid BinaryView buffer index: {error}")))?;
        let offset = usize::try_from(raw_view.offset)
            .map_err(|error| Error::io(format!("Invalid BinaryView buffer offset: {error}")))?;
        let len = usize::try_from(raw_view.length)
            .map_err(|error| Error::io(format!("Invalid BinaryView length: {error}")))?;
        let slice = src_buffers
            .get(buf_idx)
            .and_then(|buf| buf.as_slice().get(offset..offset.saturating_add(len)))
            .ok_or_else(|| Error::io("Invalid BinaryView buffer slice"))?;
        if cur_buf.len().saturating_add(len) > UTF8_VIEW_MAX_BUFFER_BYTES {
            cur_buf.shrink_to_fit();
            let next_cap = remaining_bytes.min(UTF8_VIEW_MAX_BUFFER_BYTES);
            out_buffers.push(std::mem::replace(&mut cur_buf, Vec::with_capacity(next_cap)).into());
        }
        let new_buffer_idx = u32::try_from(out_buffers.len())
            .map_err(|error| Error::io(format!("BinaryView buffer index overflow: {error}")))?;
        let new_offset = u32::try_from(cur_buf.len())
            .map_err(|error| Error::io(format!("BinaryView buffer offset overflow: {error}")))?;
        cur_buf.extend_from_slice(slice);
        remaining_bytes = remaining_bytes.saturating_sub(len);
        let mut updated = *raw_view;
        updated.buffer_idx = new_buffer_idx;
        updated.offset = new_offset;
        out_views.push(updated);
    }

    if !cur_buf.is_empty() {
        cur_buf.shrink_to_fit();
        out_buffers.push(cur_buf.into());
    }

    let compacted = ArrowBinaryViewArray::try_new(
        ArrowDataType::BinaryView,
        out_views.into(),
        out_buffers.into(),
        validity.cloned(),
    )
    .map_err(|error| Error::io(error.to_string()))?;
    Ok(Some(Box::new(compacted)))
}

fn compact_arrow_array(
    array: &ArrayRef,
    dtype: &DataType,
    force_single_buffer: bool,
) -> Result<Option<ArrayRef>> {
    match dtype {
        DataType::String => compact_utf8view_chunk(array, force_single_buffer),
        DataType::Binary => compact_binaryview_chunk(array, force_single_buffer),
        DataType::Struct(fields) => {
            if fields.is_empty() {
                return Ok(None);
            }
            let Some(struct_arr) = array.as_any().downcast_ref::<ArrowStructArray>() else {
                return Ok(None);
            };
            let children = struct_arr.values();
            if children.len() != fields.len() {
                return Ok(None);
            }
            let mut new_children: Option<Vec<ArrayRef>> = None;
            for (idx, (child, field)) in children.iter().zip(fields.iter()).enumerate() {
                if let Some(compacted_child) =
                    compact_arrow_array(child, &field.dtype, force_single_buffer)?
                {
                    let vec = new_children
                        .get_or_insert_with(|| children.get(..idx).unwrap_or_default().to_vec());
                    vec.push(compacted_child);
                } else if let Some(vec) = new_children.as_mut() {
                    vec.push(child.clone());
                }
            }
            let Some(compacted_children) = new_children else {
                return Ok(None);
            };
            let compacted = ArrowStructArray::try_new(
                array.dtype().clone(),
                struct_arr.len(),
                compacted_children,
                array.validity().cloned(),
            )
            .map_err(|error| Error::io(error.to_string()))?;
            Ok(Some(Box::new(compacted)))
        }
        DataType::List(inner) => {
            let Some(list_arr) = array.as_any().downcast_ref::<LargeListArray>() else {
                return Ok(None);
            };
            let Some(compacted_values) =
                compact_arrow_array(list_arr.values(), inner, force_single_buffer)?
            else {
                return Ok(None);
            };
            let compacted = LargeListArray::try_new(
                array.dtype().clone(),
                list_arr.offsets().clone(),
                compacted_values,
                array.validity().cloned(),
            )
            .map_err(|error| Error::io(error.to_string()))?;
            Ok(Some(Box::new(compacted)))
        }
        _ => Ok(None),
    }
}

fn compact_series_variadic_buffers(
    series: &Series,
    force_single_buffer: bool,
) -> Result<Option<Series>> {
    let dtype = series.dtype();
    if !dtype_contains_binview(dtype) {
        return Ok(None);
    }
    let chunks = series.chunks();
    let mut new_chunks: Option<Vec<ArrayRef>> = None;
    for (idx, chunk) in chunks.iter().enumerate() {
        if let Some(compacted) = compact_arrow_array(chunk, dtype, force_single_buffer)? {
            let vec =
                new_chunks.get_or_insert_with(|| chunks.get(..idx).unwrap_or_default().to_vec());
            vec.push(compacted);
        } else if let Some(vec) = new_chunks.as_mut() {
            vec.push(chunk.clone());
        }
    }
    let Some(compacted_chunks) = new_chunks else {
        return Ok(None);
    };
    Series::try_from((series.name().clone(), compacted_chunks))
        .map(Some)
        .map_err(|error| Error::io(error.to_string()))
}

fn compact_dataframe_variadic_buffers(
    df: DataFrame,
    force_single_buffer: bool,
) -> Result<DataFrame> {
    if !df
        .columns()
        .iter()
        .any(|col| dtype_contains_binview(col.dtype()))
    {
        return Ok(df);
    }
    let height = df.height();
    let cols = df.into_columns();
    let mut new_cols = Vec::with_capacity(cols.len());
    for col in cols {
        let next = if let Some(compacted) =
            compact_series_variadic_buffers(col.as_materialized_series(), force_single_buffer)?
        {
            Column::from(compacted)
        } else {
            col
        };
        new_cols.push(next);
    }
    DataFrame::new(height, new_cols).map_err(|error| Error::io(error.to_string()))
}

fn uncounted_dtype_bytes(dtype: &DataType, len: usize) -> usize {
    match dtype {
        DataType::String | DataType::Binary => len
            .saturating_mul(UTF8_VIEW_SLOT_BYTES)
            .saturating_add(len.div_ceil(8)),
        DataType::Null => len,
        DataType::Struct(fields) => {
            if fields.is_empty() {
                len
            } else {
                fields
                    .iter()
                    .map(|field| uncounted_dtype_bytes(&field.dtype, len))
                    .fold(0usize, usize::saturating_add)
            }
        }
        _ => 0,
    }
}

fn uncounted_variadic_buffer_bytes(array: &ArrayRef, dtype: &DataType) -> usize {
    match dtype {
        DataType::String => {
            array
                .as_any()
                .downcast_ref::<ArrowUtf8ViewArray>()
                .map_or(0, |binview| {
                    let block_slack = binview
                        .data_buffers()
                        .iter()
                        .map(|buf| {
                            buf.len()
                                .max(UTF8_VIEW_BLOCK_SIZE)
                                .saturating_sub(buf.len())
                                .saturating_add(UTF8_VIEW_BUFFER_OVERHEAD_BYTES)
                        })
                        .fold(0usize, usize::saturating_add);
                    let dead_bytes = binview
                        .total_buffer_len()
                        .saturating_sub(binview.total_bytes_len());
                    block_slack.saturating_add(dead_bytes)
                })
        }
        DataType::Binary => array
            .as_any()
            .downcast_ref::<ArrowBinaryViewArray>()
            .map_or(0, |binview| {
                let block_slack = binview
                    .data_buffers()
                    .iter()
                    .map(|buf| {
                        buf.len()
                            .max(UTF8_VIEW_BLOCK_SIZE)
                            .saturating_sub(buf.len())
                            .saturating_add(UTF8_VIEW_BUFFER_OVERHEAD_BYTES)
                    })
                    .fold(0usize, usize::saturating_add);
                let dead_bytes = binview
                    .total_buffer_len()
                    .saturating_sub(binview.total_bytes_len());
                block_slack.saturating_add(dead_bytes)
            }),
        _ => 0,
    }
}

fn uncounted_arrow_array_bytes(array: &ArrayRef, dtype: &DataType) -> usize {
    match dtype {
        DataType::String | DataType::Binary => {
            // `polars_arrow::compute::aggregate::memory::binview_size` only sums
            // `total_bytes_len()`, omitting the 16-byte `View` slot per element, the
            // validity bitmap, and variadic buffer minimum-block slack (`DEFAULT_BLOCK_SIZE`).
            let len = array.len();
            let view_bytes = len.saturating_mul(UTF8_VIEW_SLOT_BYTES);
            let validity_bytes = if array.null_count() > 0 {
                len.div_ceil(8)
            } else {
                0
            };
            let variadic_bytes = uncounted_variadic_buffer_bytes(array, dtype);
            view_bytes
                .saturating_add(validity_bytes)
                .saturating_add(variadic_bytes)
        }
        DataType::Null => array.len(),
        DataType::Struct(fields) => {
            if fields.is_empty() {
                return array.len();
            }
            if let Some(struct_arr) = array.as_any().downcast_ref::<ArrowStructArray>() {
                struct_arr
                    .values()
                    .iter()
                    .zip(fields.iter())
                    .map(|(child, field)| uncounted_arrow_array_bytes(child, &field.dtype))
                    .fold(0usize, usize::saturating_add)
            } else {
                uncounted_dtype_bytes(dtype, array.len())
            }
        }
        DataType::List(inner) => {
            if let Some(list_arr) = array.as_any().downcast_ref::<LargeListArray>() {
                uncounted_arrow_array_bytes(list_arr.values(), inner)
            } else {
                array.len()
            }
        }
        _ => 0,
    }
}

fn uncounted_series_overhead_bytes(series: &Series) -> usize {
    let dtype = series.dtype();
    series
        .chunks()
        .iter()
        .map(|chunk| uncounted_arrow_array_bytes(chunk, dtype))
        .fold(0usize, usize::saturating_add)
}

fn effective_dataframe_size(df: &DataFrame, per_chunk_schema_bytes: usize) -> usize {
    let row_floor = df.height().saturating_mul(ROW_OVERHEAD_BYTES);
    let cell_floor = df.height().saturating_mul(df.width());
    let uncounted_bytes = df
        .materialized_column_iter()
        .map(uncounted_series_overhead_bytes)
        .fold(0usize, usize::saturating_add);
    let schema_bytes = if df.width() == 0 {
        0
    } else {
        let n_chunks = df
            .columns()
            .iter()
            .map(Column::n_chunks)
            .max()
            .unwrap_or(1)
            .max(1);
        n_chunks.saturating_mul(per_chunk_schema_bytes)
    };
    df.estimated_size()
        .saturating_add(uncounted_bytes)
        .saturating_add(row_floor.max(cell_floor))
        .saturating_add(schema_bytes)
}

fn check_dataframe_memory_limit(
    df: &DataFrame,
    per_chunk_schema_bytes: usize,
    max_bytes: u64,
) -> Result<()> {
    let max_bytes_usize = usize::try_from(max_bytes).unwrap_or(usize::MAX);
    if effective_dataframe_size(df, per_chunk_schema_bytes) > max_bytes_usize {
        return Err(Error::io(format!(
            "JSONL in-memory size exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }
    Ok(())
}

struct MergeFrame {
    weight: usize,
    df: DataFrame,
    effective_bytes: usize,
}

struct DataFrameMergeStack {
    frames: Vec<MergeFrame>,
    total_effective_bytes: usize,
    per_chunk_schema_bytes: usize,
    max_bytes: u64,
    max_bytes_usize: usize,
}

impl DataFrameMergeStack {
    fn new(per_chunk_schema_bytes: usize, max_bytes: u64) -> Self {
        Self {
            frames: Vec::new(),
            total_effective_bytes: 0,
            per_chunk_schema_bytes,
            max_bytes,
            max_bytes_usize: usize::try_from(max_bytes).unwrap_or(usize::MAX),
        }
    }

    fn check_total(&self, candidate_bytes: usize) -> Result<()> {
        if self.total_effective_bytes.saturating_add(candidate_bytes) > self.max_bytes_usize {
            return Err(Error::io(format!(
                "JSONL in-memory size exceeds maximum allowed limit of {} bytes",
                self.max_bytes
            )));
        }
        Ok(())
    }

    fn check_can_accept_next_batch(&mut self) -> Result<()> {
        while self.frames.len() > 1
            && self
                .total_effective_bytes
                .saturating_add(self.per_chunk_schema_bytes)
                > self.max_bytes_usize
        {
            self.compact_top_two()?;
        }
        Ok(())
    }

    fn merge_frames_pair(
        &self,
        older_df: DataFrame,
        newer_df: DataFrame,
    ) -> Result<(DataFrame, usize)> {
        let mut merged = older_df;
        merged
            .vstack_mut_owned(newer_df)
            .map_err(|error| Error::io(error.to_string()))?;
        merged.rechunk_mut();
        let merged = compact_dataframe_variadic_buffers(merged, false)?;
        let merged_bytes = effective_dataframe_size(&merged, self.per_chunk_schema_bytes);
        Ok((merged, merged_bytes))
    }

    fn merge_into_stack_with_bytes(
        &mut self,
        mut cur_weight: usize,
        mut cur_df: DataFrame,
        mut cur_bytes: usize,
    ) -> Result<()> {
        if cur_bytes > self.max_bytes_usize {
            return Err(Error::io(format!(
                "JSONL in-memory size exceeds maximum allowed limit of {} bytes",
                self.max_bytes
            )));
        }
        while self.frames.last().is_some_and(|top| {
            top.weight <= cur_weight
                || self.total_effective_bytes.saturating_add(cur_bytes) > self.max_bytes_usize
        }) {
            if let Some(top) = self.frames.pop() {
                self.total_effective_bytes = self
                    .total_effective_bytes
                    .saturating_sub(top.effective_bytes);
                let (merged, merged_bytes) = self.merge_frames_pair(top.df, cur_df)?;
                cur_weight = top.weight.saturating_add(cur_weight);
                cur_df = merged;
                cur_bytes = merged_bytes;
                if cur_bytes > self.max_bytes_usize {
                    return Err(Error::io(format!(
                        "JSONL in-memory size exceeds maximum allowed limit of {} bytes",
                        self.max_bytes
                    )));
                }
            }
        }
        self.check_total(cur_bytes)?;
        self.total_effective_bytes = self.total_effective_bytes.saturating_add(cur_bytes);
        self.frames.push(MergeFrame {
            weight: cur_weight,
            df: cur_df,
            effective_bytes: cur_bytes,
        });
        Ok(())
    }

    fn compact_top_two(&mut self) -> Result<()> {
        let Some(newer) = self.frames.pop() else {
            return Ok(());
        };
        let Some(older) = self.frames.pop() else {
            self.frames.push(newer);
            return Ok(());
        };
        self.total_effective_bytes = self
            .total_effective_bytes
            .saturating_sub(newer.effective_bytes)
            .saturating_sub(older.effective_bytes);
        let (merged, merged_bytes) = self.merge_frames_pair(older.df, newer.df)?;
        let merged_weight = older.weight.saturating_add(newer.weight);
        self.merge_into_stack_with_bytes(merged_weight, merged, merged_bytes)
    }

    fn push(&mut self, batch_df: DataFrame) -> Result<()> {
        let cur_bytes = effective_dataframe_size(&batch_df, self.per_chunk_schema_bytes);
        self.merge_into_stack_with_bytes(1, batch_df, cur_bytes)?;
        let schema_pressure_limit = self.max_bytes_usize / 4;
        while self.frames.len() > 1
            && self
                .frames
                .len()
                .saturating_mul(self.per_chunk_schema_bytes)
                > schema_pressure_limit
        {
            self.compact_top_two()?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<DataFrame> {
        let Some(mut acc) = self.frames.pop() else {
            return Ok(DataFrame::empty());
        };
        self.total_effective_bytes = self
            .total_effective_bytes
            .saturating_sub(acc.effective_bytes);
        while let Some(earlier) = self.frames.pop() {
            self.total_effective_bytes = self
                .total_effective_bytes
                .saturating_sub(earlier.effective_bytes);
            let (merged, merged_bytes) = self.merge_frames_pair(earlier.df, acc.df)?;
            if merged_bytes > self.max_bytes_usize {
                return Err(Error::io(format!(
                    "JSONL in-memory size exceeds maximum allowed limit of {} bytes",
                    self.max_bytes
                )));
            }
            acc = MergeFrame {
                weight: earlier.weight.saturating_add(acc.weight),
                df: merged,
                effective_bytes: merged_bytes,
            };
        }
        self.check_total(acc.effective_bytes)?;
        Ok(acc.df)
    }
}

fn empty_schema_dataframe(row_count: usize, max_bytes: u64) -> Result<DataFrame> {
    // Match Polars' `JsonFormat::Json` behavior where a single empty object `[{}]`
    // yields an empty 0-row DataFrame while 2+ empty objects preserve row height.
    let df = if row_count <= 1 {
        DataFrame::empty()
    } else {
        DataFrame::empty_with_height(row_count)
    };
    check_dataframe_memory_limit(&df, 0, max_bytes)?;
    Ok(df)
}

#[cfg(test)]
fn fits_in_single_batch(valid_ranges: &[ByteRange], budget: JsonlBatchBudget) -> bool {
    if valid_ranges.len() > budget.max_batch_rows {
        return false;
    }
    let mut total_bytes = 2usize;
    for (idx, &range) in valid_ranges.iter().enumerate() {
        if idx > 0 {
            total_bytes = total_bytes.saturating_add(1);
        }
        total_bytes = total_bytes.saturating_add(range.len());
        if total_bytes > budget.max_batch_bytes {
            return false;
        }
    }
    true
}

fn next_batch_end(valid_ranges: &[ByteRange], start: usize, budget: JsonlBatchBudget) -> usize {
    let Some(&first) = valid_ranges.get(start) else {
        return start;
    };
    let mut end = start.saturating_add(1);
    let mut batch_bytes = first.len().saturating_add(2);
    let max_end = start
        .saturating_add(budget.max_batch_rows)
        .min(valid_ranges.len());
    while end < max_end {
        let Some(&range) = valid_ranges.get(end) else {
            break;
        };
        let next_bytes = batch_bytes.saturating_add(range.len().saturating_add(1));
        if next_bytes > budget.max_batch_bytes {
            break;
        }
        batch_bytes = next_bytes;
        end = end.saturating_add(1);
    }
    end
}

fn parse_json_array_batch(batch_bytes: Vec<u8>, schema: Arc<Schema>) -> Result<DataFrame> {
    let df = JsonReader::new(Cursor::new(batch_bytes))
        .with_json_format(JsonFormat::Json)
        .with_schema(schema)
        .finish()
        .map_err(|error| Error::io(error.to_string()))?;
    compact_dataframe_variadic_buffers(df, true)
}

fn parse_jsonl_batched_with_schema(
    bytes: Vec<u8>,
    prevalidated: PrevalidatedJsonl,
    schema: Schema,
    mode: CoerceMode,
    budget: JsonlBatchBudget,
) -> Result<DataFrame> {
    let total_rows = prevalidated.valid_ranges.len();
    if schema.is_empty() {
        drop(prevalidated);
        drop(bytes);
        return empty_schema_dataframe(total_rows, budget.max_bytes);
    }

    let root_target = CoerceType::from_schema(&schema);
    let schema = Arc::new(schema);
    let mut bytes_opt = Some(bytes);
    let mut prevalidated_opt = Some(prevalidated);
    let mut merge_stack = DataFrameMergeStack::new(budget.per_chunk_schema_bytes, budget.max_bytes);
    let mut start = 0;

    while start < total_rows {
        merge_stack.check_can_accept_next_batch()?;
        let (end, batch_bytes) = {
            let bytes_ref = bytes_opt.as_deref().unwrap_or_default();
            let valid_ranges = prevalidated_opt
                .as_ref()
                .map_or(&[][..], |p| p.valid_ranges.as_slice());
            let end = next_batch_end(valid_ranges, start, budget);
            let batch_ranges = valid_ranges.get(start..end).unwrap_or_default();
            let batch_bytes = match mode {
                CoerceMode::Lenient => coerce_jsonl_to_json_array_with_target(
                    bytes_ref,
                    batch_ranges,
                    &root_target,
                    budget.coerced_limit,
                    CoerceMode::Lenient,
                )
                .map_err(ScanError::into_driver_error)?,
                CoerceMode::Strict => match validate_jsonl_rows_strict_with_target(
                    bytes_ref,
                    batch_ranges,
                    &root_target,
                )? {
                    StrictValidation::Clean => assemble_json_array_bytes(bytes_ref, batch_ranges),
                    StrictValidation::NeedsStringify => coerce_jsonl_to_json_array_with_target(
                        bytes_ref,
                        batch_ranges,
                        &root_target,
                        budget.coerced_limit,
                        CoerceMode::Strict,
                    )
                    .map_err(ScanError::into_driver_error)?,
                },
            };
            (end, batch_bytes)
        };

        if end >= total_rows {
            prevalidated_opt = None;
            bytes_opt = None;
        }

        let batch_df = parse_json_array_batch(batch_bytes, Arc::clone(&schema))?;
        merge_stack.push(batch_df)?;
        start = end;
    }

    merge_stack.finish()
}

fn read_jsonl_dataframe(
    file_name: &str,
    infer_schema_length: Option<NonZeroUsize>,
    ignore_errors: bool,
    max_bytes: u64,
) -> Result<DataFrame> {
    let file = open_regular_file(Path::new(file_name))?;
    let file_len = file.metadata()?.len();
    if file_len > max_bytes {
        return Err(Error::io(format!(
            "JSONL file size ({file_len} bytes) exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }

    let capacity = usize::try_from(file_len).unwrap_or(0).min(16 * 1024 * 1024);
    let mut bytes = Vec::with_capacity(capacity);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(Error::io(format!(
            "JSONL file exceeds maximum allowed limit of {max_bytes} bytes"
        )));
    }

    let body = bytes.strip_prefix(UTF8_BOM).unwrap_or(&bytes);
    if let Some(algo) = detect_polars_compression_magic(body) {
        return Err(Error::io(format!(
            "Compressed {algo} file detected; open it using the corresponding compression driver (e.g. gzip:// or zstd://) instead"
        )));
    }

    let prevalidated = prevalidate_jsonl_bytes_with_limit(&bytes, ignore_errors, max_bytes)?;
    if prevalidated.valid_ranges.is_empty() {
        return Ok(DataFrame::empty());
    }

    let budget = JsonlBatchBudget::from_prevalidated(max_bytes, &prevalidated);
    let sample_len = infer_schema_length.map_or(prevalidated.valid_ranges.len(), |n| {
        prevalidated.valid_ranges.len().min(n.get())
    });
    let sample_ranges = prevalidated
        .valid_ranges
        .get(..sample_len)
        .unwrap_or(&prevalidated.valid_ranges);
    let (infer_mode, coerce_mode) = if ignore_errors {
        (SchemaInferMode::Lenient, CoerceMode::Lenient)
    } else {
        (SchemaInferMode::Strict, CoerceMode::Strict)
    };
    let schema = infer_incremental_schema(&bytes, sample_ranges, infer_mode)?;
    let df = parse_jsonl_batched_with_schema(bytes, prevalidated, schema, coerce_mode, budget)?;

    if df.height() > MAX_JSONL_ROWS {
        return Err(Error::io(format!(
            "JSONL file exceeds maximum allowed row count of {MAX_JSONL_ROWS}"
        )));
    }
    check_dataframe_memory_limit(&df, budget.per_chunk_schema_bytes, max_bytes)?;
    Ok(df)
}

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "jsonl"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        let parsed_url = Url::parse(url)?;
        let query_parameters: HashMap<String, String> =
            parsed_url.query_pairs().into_owned().collect();

        let file_name = parsed_url.to_file()?.to_string_lossy().to_string();
        let max_bytes = parse_bounded_byte_limit(
            &parsed_url,
            "max_decompressed_bytes",
            DEFAULT_MAX_JSONL_BYTES,
            DEFAULT_MAX_JSONL_BYTES,
        )?;
        let ignore_errors = query_parameters
            .get("ignore_errors")
            .is_some_and(|value| value == "true");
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
            None => None,
        };

        let table_name = rsql_driver_polars::get_table_name(&file_name)?;

        #[cfg(not(target_family = "wasm"))]
        let data_frame = tokio::task::spawn_blocking(move || {
            read_jsonl_dataframe(&file_name, infer_schema_length, ignore_errors, max_bytes)
        })
        .await
        .map_err(Error::io_from)??;

        #[cfg(target_family = "wasm")]
        let data_frame =
            read_jsonl_dataframe(&file_name, infer_schema_length, ignore_errors, max_bytes)?;

        let context = SQLContext::new();
        context.register(table_name.as_str(), data_frame.lazy());

        Connection::new(url, context).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type.media_types().contains(&"application/jsonl")
    }
}

rsql_driver::impl_dyn_driver!(Driver);

#[cfg(test)]
mod test {
    use super::*;
    use rsql_driver::{ConnectionExt, Driver as DynDriver, QueryResultExt, Value};
    use rsql_driver_test_utils::dataset_url;

    fn database_url() -> String {
        dataset_url("jsonl", "users.jsonl")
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
    async fn test_jsonl_connect_options() {
        let base = database_url();
        let driver = Driver;
        assert!(
            DynDriver::connect(
                &driver,
                &format!("{base}?ignore_errors=true&infer_schema_length=0")
            )
            .await
            .is_ok()
        );
        assert!(
            DynDriver::connect(&driver, &format!("{base}?infer_schema_length=50"))
                .await
                .is_ok()
        );
        assert!(
            DynDriver::connect(&driver, &format!("{base}?infer_schema_length=bad"))
                .await
                .is_err()
        );
    }

    fn jsonl_file_url(path: &Path) -> String {
        Url::from_file_path(path)
            .expect("valid file path")
            .as_str()
            .replacen("file://", "jsonl://", 1)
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
    async fn test_jsonl_single_line_array_cell_bomb_rejected() {
        let wide = build_wide_struct_json("k", 4_000);
        let mut line = String::from("{\"a\":[");
        line.push_str(&wide);
        for _ in 0..2_000 {
            line.push_str(",{}");
        }
        line.push_str("]}\n");

        assert!(prevalidate_jsonl_bytes(line.as_bytes(), false).is_err());
        assert!(prevalidate_jsonl_bytes(line.as_bytes(), true).is_err());

        let path = std::env::temp_dir().join(format!(
            "rsql_jsonl_single_line_bomb_{}.jsonl",
            std::process::id()
        ));
        std::fs::write(&path, line.as_bytes()).expect("write single-line bomb");
        let url = jsonl_file_url(&path);
        let res_strict = DynDriver::connect(&Driver, &url).await;
        let res_ignore = DynDriver::connect(&Driver, &format!("{url}?ignore_errors=true")).await;
        drop(std::fs::remove_file(&path));
        assert!(res_strict.is_err());
        assert!(res_ignore.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_cross_row_nested_list_struct_schema_union_rejected() {
        let wide = build_wide_struct_json("k", 4_000);

        // Forward order: row 0 has wide struct inside `a[]`, rows 1..2000 have narrow struct.
        let mut forward = String::from("{\"a\":[");
        forward.push_str(&wide);
        forward.push_str("]}\n");
        for _ in 0..2_000 {
            forward.push_str("{\"a\":[{\"k0\":1}]}\n");
        }
        assert!(prevalidate_jsonl_bytes(forward.as_bytes(), false).is_err());
        assert!(prevalidate_jsonl_bytes(forward.as_bytes(), true).is_err());

        let path = std::env::temp_dir().join(format!(
            "rsql_jsonl_nested_list_bomb_{}.jsonl",
            std::process::id()
        ));
        std::fs::write(&path, forward.as_bytes()).expect("write cross-row bomb");
        let res = DynDriver::connect(&Driver, &jsonl_file_url(&path)).await;
        drop(std::fs::remove_file(&path));
        assert!(res.is_err());

        // Reverse order: 2,000 narrow rows followed by 1 wide row.
        let mut reverse = String::new();
        for _ in 0..2_000 {
            reverse.push_str("{\"a\":[{}]}\n");
        }
        reverse.push_str("{\"a\":[");
        reverse.push_str(&wide);
        reverse.push_str("]}\n");
        assert!(prevalidate_jsonl_bytes(reverse.as_bytes(), false).is_err());

        // Nested struct inside nested list (`a[].b.k0..k3999`).
        let mut nested_struct = String::from("{\"a\":[{\"b\":");
        nested_struct.push_str(&wide);
        nested_struct.push_str("}]}\n");
        for _ in 0..2_000 {
            nested_struct.push_str("{\"a\":[{}]}\n");
        }
        assert!(prevalidate_jsonl_bytes(nested_struct.as_bytes(), false).is_err());

        // Unicode-escaped key alias (`"\u0061"` vs `"a"`).
        let mut escaped_alias = String::from("{\"\\u0061\":[");
        escaped_alias.push_str(&wide);
        escaped_alias.push_str("]}\n");
        for _ in 0..2_000 {
            escaped_alias.push_str("{\"a\":[{\"k0\":1}]}\n");
        }
        assert!(prevalidate_jsonl_bytes(escaped_alias.as_bytes(), false).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_bom_compressed_magic_rejected_without_panic() {
        let pid = std::process::id();
        for (label, magic) in [
            ("gz", b"\x1f\x8b\x08\x00\x00\x00".as_slice()),
            ("zst", b"\x28\xb5\x2f\xfd\x00\x00".as_slice()),
            ("zlib", b"\x78\x9c\x01\x00\x00\xff".as_slice()),
        ] {
            let mut bytes = UTF8_BOM.to_vec();
            bytes.extend_from_slice(magic);
            let path =
                std::env::temp_dir().join(format!("rsql_jsonl_bom_magic_{label}_{pid}.jsonl"));
            std::fs::write(&path, &bytes).expect("write bom magic");
            let url = format!("{}?ignore_errors=true", jsonl_file_url(&path));
            let res = DynDriver::connect(&Driver, &url).await;
            drop(std::fs::remove_file(&path));
            assert!(
                res.is_err(),
                "{label} with BOM must return Err instead of panicking"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_empty_list_struct_bomb_rejected() {
        let wide = build_wide_struct_json("k", MAX_JSONL_COLUMNS);
        let mut payload = String::from("{\"a\":[");
        payload.push_str(&wide);
        payload.push_str("]}\n");
        for _ in 0..50_000 {
            payload.push_str("{\"a\":[]}\n");
        }

        assert!(prevalidate_jsonl_bytes(payload.as_bytes(), false).is_err());
        assert!(prevalidate_jsonl_bytes(payload.as_bytes(), true).is_err());

        let path = std::env::temp_dir().join(format!(
            "rsql_jsonl_empty_list_bomb_{}.jsonl",
            std::process::id()
        ));
        std::fs::write(&path, payload.as_bytes()).expect("write empty-list bomb");
        let url = jsonl_file_url(&path);
        let res = DynDriver::connect(&Driver, &url).await;
        drop(std::fs::remove_file(&path));
        assert!(
            res.is_err(),
            "50,000 empty List<Struct> rows after 4,096-field struct must be rejected"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_bimodal_line_lengths_no_overallocation() -> Result<()> {
        use std::fmt::Write as _;

        // Construct a bimodal ~10 MiB JSONL file with a wide 2,048-column schema on row 0,
        // 1,040 tiny `{}\n` lines (which previously made Polars `CoreJsonReader` estimate
        // millions of rows and attempt >100 GiB preallocation), and 10 x 1 MiB string lines.
        let mut payload = String::with_capacity(11 * 1024 * 1024);
        payload.push('{');
        for i in 0..2_048 {
            if i > 0 {
                payload.push(',');
            }
            write!(payload, "\"k{i}\":1").expect("write");
        }
        payload.push_str(",\"s\":\"head\"}\n");
        for _ in 0..1_040 {
            payload.push_str("{}\n");
        }
        let big_str = "A".repeat(1024 * 1024);
        for _ in 0..10 {
            payload.push_str("{\"s\":\"");
            payload.push_str(&big_str);
            payload.push_str("\"}\n");
        }

        let path =
            std::env::temp_dir().join(format!("rsql_jsonl_bimodal_{}.jsonl", std::process::id()));
        std::fs::write(&path, payload.as_bytes())?;
        let url = jsonl_file_url(&path);
        let result = DynDriver::connect(&Driver, &url).await;
        drop(std::fs::remove_file(&path));
        let mut conn = result?;

        let table_name = format!("rsql_jsonl_bimodal_{}", std::process::id());
        let mut qr = conn
            .query(&format!("SELECT COUNT(*) FROM {table_name}"), ())
            .await?;
        let row = qr
            .next()
            .await?
            .map(rsql_driver::Row::to_owned_values)
            .transpose()?;
        assert_eq!(row, Some(vec![Value::U32(1_051)]));
        drop(qr);
        conn.close().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_empty_and_ignore_errors() -> Result<()> {
        let pid = std::process::id();

        let empty_path = std::env::temp_dir().join(format!("rsql_jsonl_empty_{pid}.jsonl"));
        std::fs::write(&empty_path, b"\n  \r\n")?;
        let empty_res = DynDriver::connect(&Driver, &jsonl_file_url(&empty_path)).await;
        drop(std::fs::remove_file(&empty_path));
        let mut empty_conn = empty_res?;
        empty_conn.close().await?;

        let mixed_path = std::env::temp_dir().join(format!("rsql_jsonl_mixed_{pid}.jsonl"));
        std::fs::write(
            &mixed_path,
            b"{\"id\":1}\nnot valid json\n123\n{\"id\":2}\n",
        )?;
        let url = jsonl_file_url(&mixed_path);
        assert!(DynDriver::connect(&Driver, &url).await.is_err());
        let ok_res = DynDriver::connect(&Driver, &format!("{url}?ignore_errors=true")).await;
        drop(std::fs::remove_file(&mixed_path));
        let mut conn = ok_res?;
        let table = format!("rsql_jsonl_mixed_{pid}");
        let mut qr = conn
            .query(&format!("SELECT id FROM {table} ORDER BY id"), ())
            .await?;
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::I64(1)])
        );
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::I64(2)])
        );
        assert!(qr.next().await?.is_none());
        drop(qr);
        conn.close().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_late_optional_fields_beyond_100_rows() -> Result<()> {
        use std::fmt::Write as _;

        let pid = std::process::id();
        let mut payload = String::new();
        for id in 1..=100 {
            writeln!(payload, "{{\"id\": {id}}}").map_err(|error| Error::io(error.to_string()))?;
        }
        payload.push_str("{\"id\": 101, \"email\": \"a@b.com\"}\n");
        for id in 102..=105 {
            writeln!(payload, "{{\"id\": {id}}}").map_err(|error| Error::io(error.to_string()))?;
        }

        let path = std::env::temp_dir().join(format!("rsql_jsonl_late_fields_{pid}.jsonl"));
        std::fs::write(&path, payload.as_bytes())?;
        let url = jsonl_file_url(&path);
        let res = DynDriver::connect(&Driver, &url).await;
        drop(std::fs::remove_file(&path));
        let mut conn = res?;

        let table = format!("rsql_jsonl_late_fields_{pid}");
        let mut qr = conn
            .query(
                &format!("SELECT id, email FROM {table} WHERE id IN (1, 101, 105) ORDER BY id"),
                (),
            )
            .await?;
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::I64(1), Value::Null])
        );
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::I64(101), Value::String("a@b.com".to_string())])
        );
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::I64(105), Value::Null])
        );
        assert!(qr.next().await?.is_none());
        drop(qr);
        conn.close().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_explicit_infer_schema_length_ignores_extra_fields() -> Result<()> {
        let pid = std::process::id();
        let payload = "{\"id\": 1}\n{\"id\": 2}\n{\"id\": 3, \"email\": \"a@b.com\"}\n";
        let path = std::env::temp_dir().join(format!("rsql_jsonl_infer_extra_{pid}.jsonl"));
        std::fs::write(&path, payload.as_bytes())?;
        let url = format!("{}?infer_schema_length=2", jsonl_file_url(&path));
        let res = DynDriver::connect(&Driver, &url).await;
        drop(std::fs::remove_file(&path));
        let mut conn = res?;

        let table = format!("rsql_jsonl_infer_extra_{pid}");
        let mut qr = conn
            .query(&format!("SELECT * FROM {table} ORDER BY id"), ())
            .await?;
        let columns: Vec<&str> = qr.schema().column_names().collect();
        assert_eq!(columns, vec!["id"]);
        for expected in 1..=3 {
            assert_eq!(
                qr.next()
                    .await?
                    .map(rsql_driver::Row::to_owned_values)
                    .transpose()?,
                Some(vec![Value::I64(expected)])
            );
        }
        assert!(qr.next().await?.is_none());
        drop(qr);
        conn.close().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_ignore_errors_post_inference_type_mismatch() -> Result<()> {
        let pid = std::process::id();
        let payload = "{\"id\": 1}\n{\"id\": 2}\n{\"id\": \"not_an_int\"}\n";
        let path = std::env::temp_dir().join(format!("rsql_jsonl_mismatch_{pid}.jsonl"));
        std::fs::write(&path, payload.as_bytes())?;
        let base_url = jsonl_file_url(&path);

        // Strict mode must reject the post-inference type mismatch.
        assert!(
            DynDriver::connect(&Driver, &format!("{base_url}?infer_schema_length=2"))
                .await
                .is_err()
        );

        let res = DynDriver::connect(
            &Driver,
            &format!("{base_url}?ignore_errors=true&infer_schema_length=2"),
        )
        .await;
        drop(std::fs::remove_file(&path));
        let mut conn = res?;

        let table = format!("rsql_jsonl_mismatch_{pid}");
        let mut qr = conn.query(&format!("SELECT id FROM {table}"), ()).await?;
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::I64(1)])
        );
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::I64(2)])
        );
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::Null])
        );
        assert!(qr.next().await?.is_none());
        drop(qr);
        conn.close().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_ignore_errors_mixed_string_object_and_list() -> Result<()> {
        let pid = std::process::id();

        let str_obj_path = std::env::temp_dir().join(format!("rsql_jsonl_str_obj_{pid}.jsonl"));
        std::fs::write(&str_obj_path, b"{\"x\":\"hi\"}\n{\"x\":{\"k\":1}}\n")?;
        let str_obj_res = DynDriver::connect(
            &Driver,
            &format!("{}?ignore_errors=true", jsonl_file_url(&str_obj_path)),
        )
        .await;
        drop(std::fs::remove_file(&str_obj_path));
        let mut conn = str_obj_res?;

        let table = format!("rsql_jsonl_str_obj_{pid}");
        let mut qr = conn.query(&format!("SELECT x FROM {table}"), ()).await?;
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::String("hi".to_string())])
        );
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::String("{\"k\":1}".to_string())])
        );
        assert!(qr.next().await?.is_none());
        drop(qr);
        conn.close().await?;

        // Also test List vs Object mismatch where Polars `try_get_supertype` fails.
        let list_obj_path = std::env::temp_dir().join(format!("rsql_jsonl_list_obj_{pid}.jsonl"));
        std::fs::write(&list_obj_path, b"{\"a\":[1,2]}\n{\"a\":{\"k\":1}}\n")?;
        let list_obj_res = DynDriver::connect(
            &Driver,
            &format!("{}?ignore_errors=true", jsonl_file_url(&list_obj_path)),
        )
        .await;
        drop(std::fs::remove_file(&list_obj_path));
        let mut list_conn = list_obj_res?;

        let list_table = format!("rsql_jsonl_list_obj_{pid}");
        let mut list_qr = list_conn
            .query(&format!("SELECT a FROM {list_table}"), ())
            .await?;
        assert_eq!(
            list_qr
                .next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::String("[1,2]".to_string())])
        );
        assert_eq!(
            list_qr
                .next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::String("{\"k\":1}".to_string())])
        );
        assert!(list_qr.next().await?.is_none());
        drop(list_qr);
        list_conn.close().await?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_strict_mode_mixed_string_object_and_array() -> Result<()> {
        let pid = std::process::id();

        // 1. Strict mode: String + Object in same column (both default and explicit infer_schema_length)
        let str_obj_path =
            std::env::temp_dir().join(format!("rsql_jsonl_strict_str_obj_{pid}.jsonl"));
        std::fs::write(
            &str_obj_path,
            b"{\"id\": 1, \"payload\": \"ok\"}\n{\"id\": 2, \"payload\": {\"code\": 200}}\n",
        )?;
        let str_obj_url = jsonl_file_url(&str_obj_path);
        let str_obj_res = DynDriver::connect(&Driver, &str_obj_url).await;
        let str_obj_infer_res =
            DynDriver::connect(&Driver, &format!("{str_obj_url}?infer_schema_length=2")).await;
        drop(std::fs::remove_file(&str_obj_path));

        let mut conn = str_obj_res?;
        let table = format!("rsql_jsonl_strict_str_obj_{pid}");
        let mut qr = conn
            .query(&format!("SELECT id, payload FROM {table} ORDER BY id"), ())
            .await?;
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::I64(1), Value::String("ok".to_string())])
        );
        assert_eq!(
            qr.next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![
                Value::I64(2),
                Value::String("{\"code\": 200}".to_string()),
            ])
        );
        assert!(qr.next().await?.is_none());
        drop(qr);
        conn.close().await?;
        str_obj_infer_res?.close().await?;

        // 2. Strict mode: String + Array in same column
        let str_arr_path =
            std::env::temp_dir().join(format!("rsql_jsonl_strict_str_arr_{pid}.jsonl"));
        std::fs::write(
            &str_arr_path,
            b"{\"id\": 1, \"tags\": \"none\"}\n{\"id\": 2, \"tags\": [\"a\", \"b\"]}\n",
        )?;
        let str_arr_res = DynDriver::connect(&Driver, &jsonl_file_url(&str_arr_path)).await;
        drop(std::fs::remove_file(&str_arr_path));
        let mut arr_conn = str_arr_res?;
        let arr_table = format!("rsql_jsonl_strict_str_arr_{pid}");
        let mut arr_qr = arr_conn
            .query(&format!("SELECT id, tags FROM {arr_table} ORDER BY id"), ())
            .await?;
        assert_eq!(
            arr_qr
                .next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::I64(1), Value::String("none".to_string())])
        );
        assert_eq!(
            arr_qr
                .next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![
                Value::I64(2),
                Value::String("[\"a\", \"b\"]".to_string()),
            ])
        );
        assert!(arr_qr.next().await?.is_none());
        drop(arr_qr);
        arr_conn.close().await?;

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_strict_mode_nested_mixed_list_and_struct() -> Result<()> {
        let pid = std::process::id();

        // 3. Strict mode: List containing mixed Object + String (List(String))
        let list_mix_path =
            std::env::temp_dir().join(format!("rsql_jsonl_strict_list_mix_{pid}.jsonl"));
        std::fs::write(&list_mix_path, b"{\"a\": [{\"x\": 1}, \"text\"]}\n")?;
        let list_mix_res = DynDriver::connect(&Driver, &jsonl_file_url(&list_mix_path)).await;
        drop(std::fs::remove_file(&list_mix_path));
        let mut list_conn = list_mix_res?;
        let list_table = format!("rsql_jsonl_strict_list_mix_{pid}");
        let mut list_qr = list_conn
            .query(&format!("SELECT a FROM {list_table}"), ())
            .await?;
        assert_eq!(
            list_qr
                .next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?,
            Some(vec![Value::Array(vec![
                Value::String("{\"x\": 1}".to_string()),
                Value::String("text".to_string()),
            ])])
        );
        assert!(list_qr.next().await?.is_none());
        drop(list_qr);
        list_conn.close().await?;

        // 4. Strict mode: Nested Struct field mixing String + Object (and Object-first order)
        let nested_path =
            std::env::temp_dir().join(format!("rsql_jsonl_strict_nested_str_{pid}.jsonl"));
        std::fs::write(
            &nested_path,
            b"{\"id\": 1, \"meta\": {\"v\": {\"k\": 1}}}\n{\"id\": 2, \"meta\": {\"v\": \"ok\"}}\n",
        )?;
        let nested_res = DynDriver::connect(&Driver, &jsonl_file_url(&nested_path)).await;
        drop(std::fs::remove_file(&nested_path));
        let mut nested_conn = nested_res?;
        let nested_table = format!("rsql_jsonl_strict_nested_str_{pid}");
        let mut nested_qr = nested_conn
            .query(
                &format!("SELECT id, meta FROM {nested_table} ORDER BY id"),
                (),
            )
            .await?;
        let row1 = nested_qr
            .next()
            .await?
            .map(rsql_driver::Row::to_owned_values)
            .transpose()?
            .expect("row 1");
        assert_eq!(row1.first(), Some(&Value::I64(1)));
        assert!(matches!(
            row1.get(1),
            Some(Value::Map(map))
                if map.get(&Value::String("v".to_string()))
                    == Some(&Value::String("{\"k\": 1}".to_string()))
        ));
        let row2 = nested_qr
            .next()
            .await?
            .map(rsql_driver::Row::to_owned_values)
            .transpose()?
            .expect("row 2");
        assert_eq!(row2.first(), Some(&Value::I64(2)));
        assert!(matches!(
            row2.get(1),
            Some(Value::Map(map))
                if map.get(&Value::String("v".to_string()))
                    == Some(&Value::String("ok".to_string()))
        ));
        assert!(nested_qr.next().await?.is_none());
        drop(nested_qr);
        nested_conn.close().await?;

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_strict_mode_non_string_mismatches_still_fail() -> Result<()> {
        let pid = std::process::id();

        // 1. Non-string mismatch with no String column: {"id": 1}\n{"id": "bad"}
        let int_bad_path =
            std::env::temp_dir().join(format!("rsql_jsonl_strict_int_bad_{pid}.jsonl"));
        std::fs::write(&int_bad_path, b"{\"id\": 1}\n{\"id\": \"bad\"}\n")?;
        let int_bad_res = DynDriver::connect(
            &Driver,
            &format!(
                "{}?infer_schema_length=1&ignore_errors=false",
                jsonl_file_url(&int_bad_path)
            ),
        )
        .await;
        drop(std::fs::remove_file(&int_bad_path));
        assert!(
            int_bad_res.is_err(),
            "strict mode must fail on Int64/String mismatch"
        );

        // 2. Non-string mismatch alongside a String column whose row triggers strict retry
        let mixed_bad_path =
            std::env::temp_dir().join(format!("rsql_jsonl_strict_mixed_bad_{pid}.jsonl"));
        std::fs::write(
            &mixed_bad_path,
            b"{\"id\": 1, \"payload\": \"ok\"}\n{\"id\": \"bad\", \"payload\": {\"code\": 200}}\n",
        )?;
        let mixed_bad_res = DynDriver::connect(
            &Driver,
            &format!(
                "{}?infer_schema_length=1&ignore_errors=false",
                jsonl_file_url(&mixed_bad_path)
            ),
        )
        .await;
        drop(std::fs::remove_file(&mixed_bad_path));
        assert!(
            mixed_bad_res.is_err(),
            "strict mode must not silently null Int64 mismatch when stringifying String column"
        );

        // 3. Incompatible List vs Object in strict mode must still fail
        let list_obj_path =
            std::env::temp_dir().join(format!("rsql_jsonl_strict_list_obj_{pid}.jsonl"));
        std::fs::write(&list_obj_path, b"{\"a\": [1, 2]}\n{\"a\": {\"k\": 1}}\n")?;
        let list_obj_res = DynDriver::connect(&Driver, &jsonl_file_url(&list_obj_path)).await;
        drop(std::fs::remove_file(&list_obj_path));
        assert!(
            list_obj_res.is_err(),
            "strict mode must preserve Polars rejection of List vs Object"
        );

        Ok(())
    }

    async fn query_jsonl_payload(
        tag: &str,
        payload: &str,
        query_params: &str,
        select_expr: &str,
    ) -> Result<Vec<Vec<Value>>> {
        let pid = std::process::id();
        let table = format!("rsql_jsonl_{tag}_{pid}");
        let path = std::env::temp_dir().join(format!("{table}.jsonl"));
        std::fs::write(&path, payload.as_bytes())?;
        let base_url = jsonl_file_url(&path);
        let url = if query_params.is_empty() {
            base_url
        } else {
            format!("{base_url}?{query_params}")
        };
        let connect_res = DynDriver::connect(&Driver, &url).await;
        drop(std::fs::remove_file(&path));
        let mut conn = connect_res?;
        let mut qr = conn
            .query(&format!("SELECT {select_expr} FROM {table}"), ())
            .await?;
        let mut rows = Vec::new();
        while let Some(row) = qr.next().await? {
            rows.push(row.to_owned_values()?);
        }
        drop(qr);
        conn.close().await?;
        Ok(rows)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_float_in_int_post_inference_mismatch() -> Result<()> {
        let payload = "{\"id\": 1}\n{\"id\": 1.9}\n";
        assert!(
            query_jsonl_payload("float_int_strict", payload, "infer_schema_length=1", "id")
                .await
                .is_err(),
            "strict mode must reject float-in-int instead of truncating 1.9 to 1"
        );
        let lenient_rows = query_jsonl_payload(
            "float_int_lenient",
            payload,
            "ignore_errors=true&infer_schema_length=1",
            "id",
        )
        .await?;
        assert_eq!(lenient_rows, vec![vec![Value::I64(1)], vec![Value::Null]]);

        // Full-file inference widens Int64 + Float64 to Float64 without data loss.
        let full_rows = query_jsonl_payload("float_int_full", payload, "", "id").await?;
        assert_eq!(
            full_rows,
            vec![vec![Value::F64(1.0)], vec![Value::F64(1.9)]]
        );

        // Nested struct float-in-int must also be rejected in strict mode.
        let nested = "{\"s\": {\"id\": 1}}\n{\"s\": {\"id\": 1.9}}\n";
        assert!(
            query_jsonl_payload("float_int_nested", nested, "infer_schema_length=1", "s")
                .await
                .is_err(),
            "strict mode must reject float-in-int inside struct"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_numeric_overflow_post_inference_and_u128_i128() -> Result<()> {
        // 1. u64 > i64::MAX after infer_schema_length=1
        let overflow_u64 = "{\"id\": 1}\n{\"id\": 10000000000000000000}\n";
        assert!(
            query_jsonl_payload(
                "overflow_u64_strict",
                overflow_u64,
                "infer_schema_length=1",
                "id"
            )
            .await
            .is_err(),
            "strict mode must reject i64 overflow instead of silently emitting null"
        );
        let lenient_u64 = query_jsonl_payload(
            "overflow_u64_lenient",
            overflow_u64,
            "ignore_errors=true&infer_schema_length=1",
            "id",
        )
        .await?;
        assert_eq!(lenient_u64, vec![vec![Value::I64(1)], vec![Value::Null]]);

        // 2. Scientific notation float 1e30 in Int64 column after infer_schema_length=1
        let overflow_exp = "{\"id\": 1}\n{\"id\": 1e30}\n";
        assert!(
            query_jsonl_payload(
                "overflow_exp_strict",
                overflow_exp,
                "infer_schema_length=1",
                "id"
            )
            .await
            .is_err(),
            "strict mode must reject 1e30 in Int64 instead of silently emitting null"
        );
        let lenient_exp = query_jsonl_payload(
            "overflow_exp_lenient",
            overflow_exp,
            "ignore_errors=true&infer_schema_length=1",
            "id",
        )
        .await?;
        assert_eq!(lenient_exp, vec![vec![Value::I64(1)], vec![Value::Null]]);

        // 3. 2^127 (i128::MAX + 1) in default strict mode must fail instead of silently producing null
        let u128_overflow = "{\"id\": 170141183460469231731687303715884105728}\n";
        assert!(
            query_jsonl_payload("u128_overflow_default", u128_overflow, "", "id")
                .await
                .is_err(),
            "default strict mode must reject 2^127 instead of silently producing null"
        );
        assert!(
            query_jsonl_payload(
                "u128_overflow_prefix",
                u128_overflow,
                "infer_schema_length=1",
                "id"
            )
            .await
            .is_err(),
            "explicit infer_schema_length strict mode must reject 2^127"
        );
        assert!(
            query_jsonl_payload(
                "u128_overflow_list",
                "{\"a\": [170141183460469231731687303715884105728]}\n",
                "",
                "a",
            )
            .await
            .is_err(),
            "default strict mode must reject 2^127 inside List<Int128>"
        );
        let lenient_u128 = query_jsonl_payload(
            "u128_overflow_lenient",
            u128_overflow,
            "ignore_errors=true",
            "id",
        )
        .await?;
        assert_eq!(lenient_u128, vec![vec![Value::Null]]);

        // 4. i128::MAX (2^127 - 1) remains valid in default strict mode
        let i128_max = "{\"id\": 170141183460469231731687303715884105727}\n";
        let max_rows = query_jsonl_payload("i128_max_default", i128_max, "", "id").await?;
        assert_eq!(max_rows.len(), 1);
        assert_ne!(max_rows.first().and_then(|r| r.first()), Some(&Value::Null));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_scalar_in_list_post_inference_mismatch() -> Result<()> {
        // 1. String scalar in List<String>
        let tags_payload = "{\"tags\": [\"a\", \"b\"]}\n{\"tags\": \"oops\"}\n";
        assert!(
            query_jsonl_payload(
                "scalar_list_str_strict",
                tags_payload,
                "infer_schema_length=1",
                "tags"
            )
            .await
            .is_err(),
            "strict mode must reject scalar string in List<String> instead of fabricating [\"oops\"]"
        );
        let tags_lenient = query_jsonl_payload(
            "scalar_list_str_lenient",
            tags_payload,
            "ignore_errors=true&infer_schema_length=1",
            "tags",
        )
        .await?;
        assert_eq!(
            tags_lenient,
            vec![
                vec![Value::Array(vec![
                    Value::String("a".to_string()),
                    Value::String("b".to_string()),
                ])],
                vec![Value::Null],
            ]
        );

        // 2. Integer scalar in List<Int64>
        let nums_payload = "{\"nums\": [1, 2]}\n{\"nums\": 99}\n";
        assert!(
            query_jsonl_payload(
                "scalar_list_int_strict",
                nums_payload,
                "infer_schema_length=1",
                "nums"
            )
            .await
            .is_err(),
            "strict mode must reject scalar int in List<Int64> instead of fabricating [99]"
        );
        let nums_lenient = query_jsonl_payload(
            "scalar_list_int_lenient",
            nums_payload,
            "ignore_errors=true&infer_schema_length=1",
            "nums",
        )
        .await?;
        assert_eq!(
            nums_lenient,
            vec![
                vec![Value::Array(vec![Value::I64(1), Value::I64(2)])],
                vec![Value::Null],
            ]
        );

        // 3. Nested scalar inside List<List<Int64>>
        let nested_payload = "{\"nested\": [[1, 2]]}\n{\"nested\": [99]}\n";
        assert!(
            query_jsonl_payload(
                "scalar_list_nested_strict",
                nested_payload,
                "infer_schema_length=1",
                "nested",
            )
            .await
            .is_err(),
            "strict mode must reject scalar inside nested List<List<Int64>>"
        );
        let nested_lenient = query_jsonl_payload(
            "scalar_list_nested_lenient",
            nested_payload,
            "ignore_errors=true&infer_schema_length=1",
            "nested",
        )
        .await?;
        assert_eq!(
            nested_lenient,
            vec![
                vec![Value::Array(vec![Value::Array(vec![
                    Value::I64(1),
                    Value::I64(2),
                ])])],
                vec![Value::Array(vec![Value::Null])],
            ]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_bool_in_numeric_mismatch() -> Result<()> {
        let int_bool = "{\"id\": 1}\n{\"id\": true}\n";
        assert!(
            query_jsonl_payload(
                "bool_int_prefix_strict",
                int_bool,
                "infer_schema_length=1",
                "id"
            )
            .await
            .is_err(),
            "strict mode must reject bool in Int64 column after infer_schema_length=1"
        );
        let int_bool_lenient = query_jsonl_payload(
            "bool_int_prefix_lenient",
            int_bool,
            "ignore_errors=true&infer_schema_length=1",
            "id",
        )
        .await?;
        assert_eq!(
            int_bool_lenient,
            vec![vec![Value::I64(1)], vec![Value::Null]]
        );

        // Default full-file strict mode also rejects bool-to-int coercion consistently.
        assert!(
            query_jsonl_payload("bool_int_full_strict", int_bool, "", "id")
                .await
                .is_err(),
            "full-file strict mode must not silently coerce bool to int"
        );

        // Bool in Float64 column after infer_schema_length=1
        let float_bool = "{\"id\": 1.5}\n{\"id\": false}\n";
        assert!(
            query_jsonl_payload(
                "bool_float_prefix_strict",
                float_bool,
                "infer_schema_length=1",
                "id"
            )
            .await
            .is_err(),
            "strict mode must reject bool in Float64 column"
        );
        let float_bool_lenient = query_jsonl_payload(
            "bool_float_prefix_lenient",
            float_bool,
            "ignore_errors=true&infer_schema_length=1",
            "id",
        )
        .await?;
        assert_eq!(
            float_bool_lenient,
            vec![vec![Value::F64(1.5)], vec![Value::Null]]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_strict_mode_consistent_with_or_without_string_column() -> Result<()> {
        let cases = [
            (
                "cons_float_plain",
                "{\"id\": 1}\n{\"id\": 1.9}\n",
                "infer_schema_length=1",
                "id",
            ),
            (
                "cons_float_str",
                "{\"id\": 1, \"payload\": \"ok\"}\n{\"id\": 1.9, \"payload\": {\"k\": 1}}\n",
                "infer_schema_length=1",
                "id",
            ),
            (
                "cons_list_plain",
                "{\"tags\": [\"a\"]}\n{\"tags\": \"oops\"}\n",
                "infer_schema_length=1",
                "tags",
            ),
            (
                "cons_list_str",
                "{\"tags\": [\"a\"], \"payload\": \"ok\"}\n{\"tags\": \"oops\", \"payload\": {\"k\": 1}}\n",
                "infer_schema_length=1",
                "tags",
            ),
            ("cons_bool_plain", "{\"id\": 1}\n{\"id\": true}\n", "", "id"),
            (
                "cons_bool_str",
                "{\"id\": 1, \"payload\": \"ok\"}\n{\"id\": true, \"payload\": {\"k\": 1}}\n",
                "",
                "id",
            ),
            (
                "cons_u128_plain",
                "{\"id\": 170141183460469231731687303715884105728}\n{\"id\": 1}\n",
                "",
                "id",
            ),
            (
                "cons_u128_str",
                "{\"id\": 170141183460469231731687303715884105728, \"payload\": \"ok\"}\n{\"id\": 1, \"payload\": {\"k\": 1}}\n",
                "",
                "id",
            ),
        ];

        for (tag, payload, params, col) in cases {
            assert!(
                query_jsonl_payload(tag, payload, params, col)
                    .await
                    .is_err(),
                "strict mode case '{tag}' must fail consistently regardless of unrelated String column"
            );
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_oversized_key_rejected() {
        let max_key = "k".repeat(MAX_JSONL_KEY_BYTES);
        let at_limit = format!("{{\"{max_key}\": 1}}\n");
        assert!(prevalidate_jsonl_bytes(at_limit.as_bytes(), false).is_ok());
        assert!(prevalidate_jsonl_bytes(at_limit.as_bytes(), true).is_ok());

        let over_key = "k".repeat(MAX_JSONL_KEY_BYTES + 1);
        let over_limit = format!("{{\"{over_key}\": 1}}\n");
        for ignore_errors in [false, true] {
            let err = prevalidate_jsonl_bytes(over_limit.as_bytes(), ignore_errors)
                .err()
                .expect("oversized key must fail");
            assert!(err.to_string().contains("exceeds maximum"));
        }

        // Unicode-escaped key whose decoded UTF-8 length exceeds MAX_JSONL_KEY_BYTES (1,025 x 4 bytes = 4,100)
        let escaped_over_key = "\\ud83d\\ude00".repeat((MAX_JSONL_KEY_BYTES / 4) + 1);
        let escaped_over = format!("{{\"{escaped_over_key}\": 1}}\n");
        assert!(prevalidate_jsonl_bytes(escaped_over.as_bytes(), false).is_err());
        assert!(prevalidate_jsonl_bytes(escaped_over.as_bytes(), true).is_err());

        // Oversized nested object key
        let nested_over = format!("{{\"nested\": {{\"{over_key}\": 1}}}}\n");
        assert!(prevalidate_jsonl_bytes(nested_over.as_bytes(), false).is_err());
        assert!(prevalidate_jsonl_bytes(nested_over.as_bytes(), true).is_err());

        // End-to-end driver connect rejects in both strict and ignore_errors=true modes
        let path = std::env::temp_dir().join(format!(
            "rsql_jsonl_oversized_key_{}.jsonl",
            std::process::id()
        ));
        std::fs::write(&path, over_limit.as_bytes()).expect("write oversized key");
        let url = jsonl_file_url(&path);
        let res_strict = DynDriver::connect(&Driver, &url).await;
        let res_lenient = DynDriver::connect(&Driver, &format!("{url}?ignore_errors=true")).await;
        drop(std::fs::remove_file(&path));
        assert!(res_strict.is_err());
        assert!(res_lenient.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_total_schema_key_bytes_rejected() {
        use std::fmt::Write as _;

        // Repeating the same 4 KiB key across many rows counts toward total distinct key bytes only once.
        let single_max_key = "k".repeat(MAX_JSONL_KEY_BYTES);
        let mut repeated = String::new();
        for i in 0..100 {
            writeln!(repeated, "{{\"{single_max_key}\": {i}}}").expect("write");
        }
        let pre = prevalidate_jsonl_bytes(repeated.as_bytes(), false)
            .expect("repeated single key must be allowed");
        assert_eq!(pre.total_schema_key_bytes, MAX_JSONL_KEY_BYTES);

        // Exactly MAX_JSONL_SCHEMA_KEY_BYTES across 64 distinct 4 KiB keys is allowed.
        let key_count = MAX_JSONL_SCHEMA_KEY_BYTES / MAX_JSONL_KEY_BYTES;
        let mut at_limit = String::new();
        for i in 0..key_count {
            let prefix = format!("k{i:03}_");
            let pad = "a".repeat(MAX_JSONL_KEY_BYTES - prefix.len());
            writeln!(at_limit, "{{\"{prefix}{pad}\": 1}}").expect("write");
        }
        let pre_at = prevalidate_jsonl_bytes(at_limit.as_bytes(), false)
            .expect("schema keys at exact byte budget must succeed");
        assert_eq!(pre_at.total_schema_key_bytes, MAX_JSONL_SCHEMA_KEY_BYTES);

        // One additional 1-byte key pushes cumulative distinct schema key bytes over the limit.
        let mut over_limit = at_limit;
        over_limit.push_str("{\"z\": 1}\n");
        for ignore_errors in [false, true] {
            let err = prevalidate_jsonl_bytes(over_limit.as_bytes(), ignore_errors)
                .err()
                .expect("schema key bytes over limit must fail");
            assert!(err.to_string().contains("exceeds maximum"));
        }

        // End-to-end driver connect rejects in both strict and ignore_errors=true modes.
        let path = std::env::temp_dir().join(format!(
            "rsql_jsonl_schema_key_bytes_{}.jsonl",
            std::process::id()
        ));
        std::fs::write(&path, over_limit.as_bytes()).expect("write schema key bytes bomb");
        let url = jsonl_file_url(&path);
        let res_strict = DynDriver::connect(&Driver, &url).await;
        let res_lenient = DynDriver::connect(&Driver, &format!("{url}?ignore_errors=true")).await;
        drop(std::fs::remove_file(&path));
        assert!(res_strict.is_err());
        assert!(res_lenient.is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_high_row_count_large_key_linear_schema_inference() -> Result<()> {
        let large_key = format!("k{}", "a".repeat(2_047));
        let empty_rows = 50_000usize;
        let expected_rows = u32::try_from(empty_rows + 1).expect("row count fits u32");

        let mut payload = String::with_capacity(large_key.len() + 32 + empty_rows * 3);
        payload.push_str("{\"");
        payload.push_str(&large_key);
        payload.push_str("\": 42}\n");
        for _ in 0..empty_rows {
            payload.push_str("{}\n");
        }

        let pre = prevalidate_jsonl_bytes(payload.as_bytes(), false)?;
        assert_eq!(pre.valid_ranges.len(), empty_rows + 1);

        let pid = std::process::id();
        let table = format!("rsql_jsonl_high_rows_large_key_{pid}");
        let path = std::env::temp_dir().join(format!("{table}.jsonl"));
        std::fs::write(&path, payload.as_bytes())?;
        let base_url = jsonl_file_url(&path);

        let modes = [
            ("strict_full", String::new()),
            (
                "strict_infer_schema_length",
                format!("infer_schema_length={}", empty_rows + 1),
            ),
            ("lenient_ignore_errors", "ignore_errors=true".to_string()),
        ];

        for (label, params) in modes {
            let url = if params.is_empty() {
                base_url.clone()
            } else {
                format!("{base_url}?{params}")
            };
            let start = std::time::Instant::now();
            let mut conn = DynDriver::connect(&Driver, &url).await?;
            let elapsed = start.elapsed();
            assert!(
                elapsed < std::time::Duration::from_secs(5),
                "{label} took too long ({elapsed:?}), indicating quadratic schema inference"
            );

            let mut qr = conn
                .query(
                    &format!("SELECT COUNT(*), MAX({large_key}) FROM {table}"),
                    (),
                )
                .await?;
            let row = qr
                .next()
                .await?
                .map(rsql_driver::Row::to_owned_values)
                .transpose()?;
            assert_eq!(row, Some(vec![Value::U32(expected_rows), Value::I64(42)]));
            drop(qr);
            conn.close().await?;
        }
        drop(std::fs::remove_file(&path));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_over_budget_mixed_types_and_nested_array_linear() -> Result<()> {
        let large_key = format!("k{}", "a".repeat(2_047));

        // Verify over-budget strict String+Object stringification.
        let mut mixed_strict = format!(
            "{{\"{large_key}\": 1, \"payload\": \"ok\"}}\n{{\"payload\": {{\"code\": 200}}}}\n"
        );
        for _ in 0..10_000 {
            mixed_strict.push_str("{}\n");
        }
        let mixed_rows =
            query_jsonl_payload("over_budget_strict_str_obj", &mixed_strict, "", "payload").await?;
        assert_eq!(mixed_rows.len(), 10_002);
        assert_eq!(
            mixed_rows.first(),
            Some(&vec![Value::String("ok".to_string())])
        );
        assert_eq!(
            mixed_rows.get(1),
            Some(&vec![Value::String("{\"code\": 200}".to_string())])
        );

        // Verify over-budget List+Object rejection in strict mode vs String coercion in lenient mode.
        let mut list_obj =
            format!("{{\"{large_key}\": 1, \"a\": [1, 2]}}\n{{\"a\": {{\"k\": 1}}}}\n");
        for _ in 0..10_000 {
            list_obj.push_str("{}\n");
        }
        assert!(
            query_jsonl_payload("over_budget_list_obj_strict", &list_obj, "", "a")
                .await
                .is_err(),
            "over-budget strict mode must reject List vs Object"
        );
        let lenient_rows = query_jsonl_payload(
            "over_budget_list_obj_lenient",
            &list_obj,
            "ignore_errors=true",
            "a",
        )
        .await?;
        assert_eq!(lenient_rows.len(), 10_002);
        assert_eq!(
            lenient_rows.first(),
            Some(&vec![Value::String("[1, 2]".to_string())])
        );
        assert_eq!(
            lenient_rows.get(1),
            Some(&vec![Value::String("{\"k\": 1}".to_string())])
        );

        // Single-row nested array of 10,000 empty structs after a 2 KiB key also stays linear.
        let mut nested_array = format!("{{\"a\": [{{\"{large_key}\": 1}}");
        for _ in 0..10_000 {
            nested_array.push_str(", {}");
        }
        nested_array.push_str("]}\n");
        let pre = prevalidate_jsonl_bytes(nested_array.as_bytes(), false)?;
        assert_eq!(pre.valid_ranges.len(), 1);
        let nested_rows =
            query_jsonl_payload("over_budget_nested_array", &nested_array, "", "COUNT(*)").await?;
        assert_eq!(nested_rows, vec![vec![Value::U32(1)]]);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_duplicate_object_keys_rejected_and_skipped() -> Result<()> {
        let dup_cases = [
            ("dup_literal", "{\"a\": 1, \"a\": 2}\n"),
            ("dup_type_conflict", "{\"a\": 1, \"a\": \"hello\"}\n"),
            ("dup_unicode_ascii", "{\"a\": 1, \"\\u0061\": 2}\n"),
            ("dup_unicode_non_ascii", "{\"\\u00e9\": 1, \"é\": 2}\n"),
            ("dup_nested_struct", "{\"s\": {\"a\": 1, \"a\": 2}}\n"),
            (
                "dup_nested_array_struct",
                "{\"arr\": [{\"x\": 1, \"\\u0078\": 2}]}\n",
            ),
        ];

        for (tag, payload) in dup_cases {
            assert!(
                prevalidate_jsonl_bytes(payload.as_bytes(), false).is_err(),
                "{tag}: strict prevalidation must reject duplicate keys"
            );
            assert!(
                query_jsonl_payload(tag, payload, "", "*").await.is_err(),
                "{tag}: strict connect must reject duplicate keys"
            );
            assert!(
                query_jsonl_payload(
                    &format!("{tag}_infer1"),
                    payload,
                    "infer_schema_length=1",
                    "*"
                )
                .await
                .is_err(),
                "{tag}: infer_schema_length=1 strict connect must reject duplicate keys"
            );
            let pre_lenient = prevalidate_jsonl_bytes(payload.as_bytes(), true)?;
            assert!(
                pre_lenient.valid_ranges.is_empty(),
                "{tag}: ignore_errors=true must skip duplicate-key line"
            );
        }

        // ignore_errors=true skips duplicate-key rows while preserving valid rows without corruption.
        let mixed =
            "{\"a\": 10}\n{\"a\": 1, \"a\": \"hello\"}\n{\"a\": 1, \"\\u0061\": 2}\n{\"a\": 20}\n";
        let rows =
            query_jsonl_payload("dup_mixed_lenient", mixed, "ignore_errors=true", "a").await?;
        assert_eq!(rows, vec![vec![Value::I64(10)], vec![Value::I64(20)]]);

        // Duplicate key inside a column outside infer_schema_length must still never reach Polars.
        let extra_dup = "{\"id\": 1}\n{\"id\": 2, \"extra\": {\"k\": 1, \"k\": 2}}\n{\"id\": 3}\n";
        assert!(
            query_jsonl_payload("dup_extra_strict", extra_dup, "infer_schema_length=1", "id")
                .await
                .is_err()
        );
        let extra_rows = query_jsonl_payload(
            "dup_extra_lenient",
            extra_dup,
            "ignore_errors=true&infer_schema_length=1",
            "id",
        )
        .await?;
        assert_eq!(extra_rows, vec![vec![Value::I64(1)], vec![Value::I64(3)]]);

        // Duplicate-key OOM PoC shape (thousands of duplicate keys on row 0 + many `{}` rows)
        // must be rejected/skipped immediately without reaching Polars.
        let mut oom_poc = String::from("{\"s\":{");
        for i in 0..5_000 {
            if i > 0 {
                oom_poc.push(',');
            }
            oom_poc.push_str("\"a\":1");
        }
        oom_poc.push_str("}}\n");
        for _ in 0..1_000 {
            oom_poc.push_str("{}\n");
        }
        assert!(prevalidate_jsonl_bytes(oom_poc.as_bytes(), false).is_err());
        let poc_lenient = prevalidate_jsonl_bytes(oom_poc.as_bytes(), true)?;
        assert_eq!(poc_lenient.valid_ranges.len(), 1_000);
        assert_eq!(poc_lenient.total_distinct_keys, 0);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_depth_weighted_schema_amplification_rejected() {
        use std::fmt::Write as _;

        // 1. Many columns x deep nested lists: {"k0": [[...(126)...]], ..., "k31": [[...(126)...]]}
        let open_lists = "[".repeat(126);
        let close_lists = "]".repeat(126);
        let mut deep_lists = String::from("{");
        for i in 0..32 {
            if i > 0 {
                deep_lists.push(',');
            }
            write!(deep_lists, "\"k{i}\":{open_lists}{close_lists}").expect("write");
        }
        deep_lists.push_str("}\n");
        for ignore_errors in [false, true] {
            let err = prevalidate_jsonl_bytes(deep_lists.as_bytes(), ignore_errors)
                .err()
                .expect("deep nested-list amplification must be rejected");
            assert!(err.to_string().contains("exceeds maximum"));
        }
        assert!(
            query_jsonl_payload("deep_list_amp_strict", &deep_lists, "", "*")
                .await
                .is_err()
        );
        assert!(
            query_jsonl_payload(
                "deep_list_amp_lenient",
                &deep_lists,
                "ignore_errors=true",
                "*"
            )
            .await
            .is_err()
        );

        // 2. Deep list wrapping a wide struct: {"a": [[...(100)... {"k0":1,..., "k400":1} ...]]}
        let wide_struct = build_wide_struct_json("k", 400);
        let deep_wide = format!(
            "{{\"a\":{}{}{}}}\n",
            "[".repeat(100),
            wide_struct,
            "]".repeat(100)
        );
        assert!(prevalidate_jsonl_bytes(deep_wide.as_bytes(), false).is_err());
        assert!(prevalidate_jsonl_bytes(deep_wide.as_bytes(), true).is_err());

        // 3. Deep long keys amplification exceeding weighted_schema_key_bytes
        let mut deep_long_keys = String::new();
        for _ in 0..60 {
            deep_long_keys.push_str("{\"a\":");
        }
        deep_long_keys.push('{');
        for i in 0..100 {
            if i > 0 {
                deep_long_keys.push(',');
            }
            let prefix = format!("k{i:03}_");
            let pad = "x".repeat(512 - prefix.len());
            write!(deep_long_keys, "\"{prefix}{pad}\":1").expect("write");
        }
        deep_long_keys.push('}');
        for _ in 0..60 {
            deep_long_keys.push('}');
        }
        deep_long_keys.push('\n');
        assert!(prevalidate_jsonl_bytes(deep_long_keys.as_bytes(), false).is_err());
        assert!(prevalidate_jsonl_bytes(deep_long_keys.as_bytes(), true).is_err());
    }

    fn build_nested_empty_key_chain(depth: usize) -> String {
        let mut out = String::new();
        for _ in 0..depth {
            out.push_str("{\"\":");
        }
        out.push('1');
        for _ in 0..depth {
            out.push('}');
        }
        out
    }

    fn build_empty_key_binary_tree(depth: usize) -> String {
        if depth == 0 {
            return "1".to_string();
        }
        let child = build_empty_key_binary_tree(depth - 1);
        format!("{{\"\":{child},\"a\":{child}}}")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_nested_empty_key_amplification_rejected() {
        use std::fmt::Write as _;

        // 1. Multiple columns of deeply nested empty-key structs
        let chain = build_nested_empty_key_chain(100);
        let mut wide_empty = String::from("{");
        for i in 0..10 {
            if i > 0 {
                wide_empty.push(',');
            }
            write!(wide_empty, "\"k{i}\":{chain}").expect("write");
        }
        wide_empty.push_str("}\n");
        assert!(prevalidate_jsonl_bytes(wide_empty.as_bytes(), false).is_err());
        assert!(prevalidate_jsonl_bytes(wide_empty.as_bytes(), true).is_err());
        assert!(
            query_jsonl_payload("empty_key_amp_strict", &wide_empty, "", "*")
                .await
                .is_err()
        );
        assert!(
            query_jsonl_payload(
                "empty_key_amp_lenient",
                &wide_empty,
                "ignore_errors=true",
                "*"
            )
            .await
            .is_err()
        );

        // 2. Branching binary tree of "" and "a" structs (2^13 = 8,192 leaves, >16,384 keys)
        let mut tree = build_empty_key_binary_tree(13);
        tree.push('\n');
        assert!(prevalidate_jsonl_bytes(tree.as_bytes(), false).is_err());
        assert!(prevalidate_jsonl_bytes(tree.as_bytes(), true).is_err());

        // 3. Empty key "" charges non-zero schema key bytes (cannot bypass MAX_JSONL_SCHEMA_KEY_BYTES)
        let key_count = MAX_JSONL_SCHEMA_KEY_BYTES / MAX_JSONL_KEY_BYTES;
        let mut at_limit = String::new();
        for i in 0..key_count {
            let prefix = format!("k{i:03}_");
            let pad = "a".repeat(MAX_JSONL_KEY_BYTES - prefix.len());
            writeln!(at_limit, "{{\"{prefix}{pad}\": 1}}").expect("write");
        }
        at_limit.push_str("{\"\": 1}\n");
        assert!(prevalidate_jsonl_bytes(at_limit.as_bytes(), false).is_err());
        assert!(prevalidate_jsonl_bytes(at_limit.as_bytes(), true).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_ignore_errors_corrupted_wide_line_does_not_pollute_tracker() -> Result<()> {
        use std::fmt::Write as _;

        let wide = build_wide_struct_json("k", 4_000);
        let wide_inner = wide
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .expect("wide struct braces");

        let mut payload = String::new();
        // Corrupted wide line (syntax error after 4,000 keys)
        writeln!(payload, "{{{wide_inner}, BROKEN").expect("write");
        // Duplicate-key wide line (duplicate k0 after 4,000 keys)
        writeln!(payload, "{{{wide_inner}, \"k0\": 2}}").expect("write");
        // Non-object wide array line
        writeln!(payload, "[{wide}]").expect("write");
        // 2,000 valid 1-column rows: would exceed MAX_JSONL_CELLS (2000 * 4001 = 8,002,000)
        // if any skipped line polluted JsonlSchemaTracker.
        for id in 0..2_000 {
            writeln!(payload, "{{\"id\": {id}}}").expect("write");
        }

        let pre = prevalidate_jsonl_bytes(payload.as_bytes(), true)?;
        assert_eq!(pre.valid_ranges.len(), 2_000);
        assert_eq!(pre.total_distinct_keys, 1);

        let rows = query_jsonl_payload(
            "corrupted_wide_no_pollute",
            &payload,
            "ignore_errors=true",
            "COUNT(*)",
        )
        .await?;
        assert_eq!(rows, vec![vec![Value::U32(2_000)]]);

        // Hard resource-limit violations on malformed lines must STILL fail under ignore_errors=true.
        let over_cols = build_wide_struct_json("k", MAX_JSONL_COLUMNS + 1);
        let over_cols_broken = format!("{}, BROKEN\n", over_cols.trim_end_matches('}'));
        assert!(prevalidate_jsonl_bytes(over_cols_broken.as_bytes(), true).is_err());

        let over_depth_broken = format!("{{\"a\":{}BROKEN\n", "[".repeat(MAX_JSONL_DEPTH + 2));
        assert!(prevalidate_jsonl_bytes(over_depth_broken.as_bytes(), true).is_err());

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_extreme_exponent_floats_no_misparse() -> Result<()> {
        for (tag, token) in [
            ("exp_zero_huge", "0e10000000000"),
            ("exp_neg_huge", "1e-10000000000"),
            ("exp_i32_wrap", "1e-4294967296"),
        ] {
            let single = format!("{{\"v\": {token}}}\n");
            assert!(
                query_jsonl_payload(&format!("{tag}_strict"), &single, "", "v")
                    .await
                    .is_err(),
                "{tag}: strict default mode must reject extreme-exponent float"
            );
            assert!(
                query_jsonl_payload(
                    &format!("{tag}_infer1"),
                    &single,
                    "infer_schema_length=1",
                    "v"
                )
                .await
                .is_err(),
                "{tag}: infer_schema_length=1 strict mode must reject extreme-exponent float"
            );

            // Lenient mode with preceding Float64 must emit null rather than a misparsed value (e.g. 1.0).
            let with_float = format!("{{\"v\": 1.5}}\n{{\"v\": {token}}}\n");
            let lenient_rows = query_jsonl_payload(
                &format!("{tag}_lenient"),
                &with_float,
                "ignore_errors=true&infer_schema_length=1",
                "v",
            )
            .await?;
            assert_eq!(lenient_rows, vec![vec![Value::F64(1.5)], vec![Value::Null]]);

            // Mixed with String must preserve exact raw token instead of simd-json's misparsed "1.0".
            let with_str = format!("{{\"v\": \"ok\"}}\n{{\"v\": {token}}}\n");
            let str_strict =
                query_jsonl_payload(&format!("{tag}_str_strict"), &with_str, "", "v").await?;
            assert_eq!(
                str_strict,
                vec![
                    vec![Value::String("ok".to_string())],
                    vec![Value::String(token.to_string())],
                ]
            );
            let str_lenient = query_jsonl_payload(
                &format!("{tag}_str_lenient"),
                &with_str,
                "ignore_errors=true",
                "v",
            )
            .await?;
            assert_eq!(
                str_lenient,
                vec![
                    vec![Value::String("ok".to_string())],
                    vec![Value::String(token.to_string())],
                ]
            );
        }

        // Normal scientific-notation floats continue to parse cleanly.
        let normal = "{\"v\": 1.25e-100}\n{\"v\": 2.5e+200}\n";
        let normal_rows = query_jsonl_payload("exp_normal", normal, "", "v").await?;
        assert_eq!(
            normal_rows,
            vec![vec![Value::F64(1.25e-100)], vec![Value::F64(2.5e+200)]]
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_depth_limit_consistency_and_legitimate_shapes() -> Result<()> {
        use std::fmt::Write as _;

        // Exact depth boundary: primitive at depth == MAX_JSONL_DEPTH passes;
        // primitive at depth == MAX_JSONL_DEPTH + 1 is rejected consistently.
        let at_max_depth = format!(
            "{{\"a\":{}1{}}}\n",
            "[".repeat(MAX_JSONL_DEPTH - 1),
            "]".repeat(MAX_JSONL_DEPTH - 1)
        );
        assert!(prevalidate_jsonl_bytes(at_max_depth.as_bytes(), false).is_ok());

        let over_max_depth = format!(
            "{{\"a\":{}1{}}}\n",
            "[".repeat(MAX_JSONL_DEPTH),
            "]".repeat(MAX_JSONL_DEPTH)
        );
        assert!(prevalidate_jsonl_bytes(over_max_depth.as_bytes(), false).is_err());
        assert!(prevalidate_jsonl_bytes(over_max_depth.as_bytes(), true).is_err());

        // Legitimate shallow wide JSONL (1,000 columns, 5 rows) succeeds end-to-end.
        let mut wide_payload = String::new();
        let wide_row = build_wide_struct_json("c", 1_000);
        for _ in 0..5 {
            writeln!(wide_payload, "{wide_row}").expect("write");
        }
        let wide_rows =
            query_jsonl_payload("legit_shallow_wide", &wide_payload, "", "COUNT(*)").await?;
        assert_eq!(wide_rows, vec![vec![Value::U32(5)]]);

        // Legitimate narrow nested JSONL (depth 20, 5 rows) succeeds end-to-end.
        let mut nested_row = String::new();
        for _ in 0..20 {
            nested_row.push_str("{\"n\":");
        }
        nested_row.push_str("42");
        for _ in 0..20 {
            nested_row.push('}');
        }
        let mut nested_payload = String::new();
        for _ in 0..5 {
            writeln!(nested_payload, "{nested_row}").expect("write");
        }
        let nested_rows =
            query_jsonl_payload("legit_narrow_nested", &nested_payload, "", "COUNT(*)").await?;
        assert_eq!(nested_rows, vec![vec![Value::U32(5)]]);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_multi_batch_parsing_all_paths() -> Result<()> {
        use std::fmt::Write as _;

        // 20,000 rows exceed the 8,192-row batch cap so all three parse paths exercise
        // multi-batch parsing and `vstack_mut_owned`.
        let row_count = 20_000usize;
        let expected_count = u32::try_from(row_count).expect("row count fits u32");
        let expected_sum: i64 = (0..i64::try_from(row_count).expect("fits i64")).sum();

        let mut payload = String::with_capacity(row_count * 24);
        for i in 0..row_count {
            writeln!(payload, "{{\"id\": {i}, \"label\": \"r{i}\"}}").expect("write");
        }

        let pre = prevalidate_jsonl_bytes(payload.as_bytes(), false)?;
        let default_budget = JsonlBatchBudget::from_prevalidated(DEFAULT_MAX_JSONL_BYTES, &pre);
        assert!(
            !fits_in_single_batch(&pre.valid_ranges, default_budget),
            "20,000-row payload must span multiple batches"
        );

        let modes = [
            ("multi_batch_strict_full", ""),
            ("multi_batch_strict_infer", "infer_schema_length=100"),
            ("multi_batch_lenient", "ignore_errors=true"),
            // Tight max_decompressed_bytes forces smaller batches even on smaller slices.
            ("multi_batch_tight_budget", "max_decompressed_bytes=4194304"),
        ];

        for (tag, params) in modes {
            let rows = query_jsonl_payload(
                tag,
                &payload,
                params,
                "COUNT(*) AS row_count, SUM(id) AS total_id, MIN(id) AS min_id, MAX(id) AS max_id",
            )
            .await?;
            assert_eq!(
                rows,
                vec![vec![
                    Value::U32(expected_count),
                    Value::I64(expected_sum),
                    Value::I64(0),
                    Value::I64(i64::try_from(row_count - 1).expect("fits i64")),
                ]],
                "{tag}: multi-batch values must match exactly"
            );
        }

        // Verify cross-batch row values at batch boundaries (row 0, row 8192, last row).
        let boundary_rows = query_jsonl_payload(
            "multi_batch_boundaries",
            &payload,
            "max_decompressed_bytes=4194304",
            "id, label",
        )
        .await?;
        assert_eq!(boundary_rows.len(), row_count);
        assert_eq!(
            boundary_rows.first(),
            Some(&vec![Value::I64(0), Value::String("r0".to_string())])
        );
        assert_eq!(
            boundary_rows.get(8_192),
            Some(&vec![Value::I64(8_192), Value::String("r8192".to_string()),])
        );
        assert_eq!(
            boundary_rows.last(),
            Some(&vec![
                Value::I64(19_999),
                Value::String("r19999".to_string()),
            ])
        );

        // Cross-batch schema widening (Int64 in batch 0, Float64 in batch 1) and
        // String + Object / String + extreme-number coercion in batch 1.
        let mut mixed_payload = String::with_capacity(10_000 * 32);
        for i in 0..9_998 {
            writeln!(mixed_payload, "{{\"v\": {i}, \"note\": \"ok\"}}").expect("write");
        }
        mixed_payload.push_str("{\"v\": 1.5, \"note\": {\"nested\": 1}}\n");
        mixed_payload.push_str("{\"v\": 2.5, \"note\": 1e309}\n");

        let mixed_rows = query_jsonl_payload(
            "multi_batch_mixed",
            &mixed_payload,
            "",
            "COUNT(*) AS row_count, MAX(v) AS max_v",
        )
        .await?;
        assert_eq!(
            mixed_rows,
            vec![vec![Value::U32(10_000), Value::F64(9_997.0)]]
        );
        let tail_notes =
            query_jsonl_payload("multi_batch_mixed_tail", &mixed_payload, "", "note").await?;
        assert_eq!(tail_notes.len(), 10_000);
        assert_eq!(
            tail_notes.get(9_998),
            Some(&vec![Value::String("{\"nested\": 1}".to_string())])
        );
        assert_eq!(
            tail_notes.get(9_999),
            Some(&vec![Value::String("1e309".to_string())])
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_empty_struct_and_empty_object_amplification_bounded() -> Result<()> {
        // 1. Multi-batch empty-struct (`{"":{}}\n`) parses cleanly across batches when within
        //    the memory budget, and is rejected when row overhead exceeds `max_decompressed_bytes`.
        let empty_struct_rows = 20_000usize;
        let empty_struct_payload = "{\"\":{}}\n".repeat(empty_struct_rows);

        // Under a 160 KiB budget, raw payload is 160,000 bytes (<= 163,840 B), but row overhead
        // (20,000 * 8 = 160,000 B) + chunk overhead exceeds 160,000 B; at 128 KiB (131,072 B)
        // or 150,000 B for 20,000 rows of `{}\n` (60,000 B raw), row overhead (160,000 B) rejects it!
        let empty_struct_ok = query_jsonl_payload(
            "empty_struct_multi_batch_ok",
            &empty_struct_payload,
            "max_decompressed_bytes=1048576",
            "COUNT(*)",
        )
        .await?;
        assert_eq!(
            empty_struct_ok,
            vec![vec![Value::U32(
                u32::try_from(empty_struct_rows).expect("fits u32")
            )]]
        );

        let empty_struct_too_tight = "{\"\":{}}\n".repeat(10_000); // 80,000 bytes raw; 10,000 * 8 = 80,000 + chunks > 80,000
        assert!(
            query_jsonl_payload(
                "empty_struct_tight_reject",
                &empty_struct_too_tight,
                "max_decompressed_bytes=80000",
                "COUNT(*)",
            )
            .await
            .is_err(),
            "empty-struct rows exceeding max_decompressed_bytes row+chunk overhead must be rejected"
        );

        // 2. Empty-object (`{}\n`) amplification: 20,000 lines is only 60,000 bytes on disk,
        //    yet 20,000 * 8 = 160,000 bytes of row overhead exceeds a 100,000-byte limit.
        let empty_obj_payload = "{}\n".repeat(20_000);
        assert!(
            query_jsonl_payload(
                "empty_obj_amp_strict",
                &empty_obj_payload,
                "max_decompressed_bytes=100000",
                "COUNT(*)",
            )
            .await
            .is_err(),
            "excessive empty-object rows must be rejected under tight max_decompressed_bytes"
        );
        assert!(
            query_jsonl_payload(
                "empty_obj_amp_lenient",
                &empty_obj_payload,
                "ignore_errors=true&max_decompressed_bytes=100000",
                "COUNT(*)",
            )
            .await
            .is_err(),
            "excessive empty-object rows must also be rejected under ignore_errors=true"
        );

        // Single `{}` matches Polars' 0-row empty DataFrame; 2+ `{}` preserves exact height.
        let pid = std::process::id();
        let single_path = std::env::temp_dir().join(format!("rsql_jsonl_single_empty_{pid}.jsonl"));
        std::fs::write(&single_path, b"{}\n")?;
        let single_df = read_jsonl_dataframe(
            single_path.to_str().expect("utf8 path"),
            None,
            false,
            DEFAULT_MAX_JSONL_BYTES,
        )?;
        drop(std::fs::remove_file(&single_path));
        assert_eq!(single_df.shape(), (0, 0));

        let multi_path = std::env::temp_dir().join(format!("rsql_jsonl_multi_empty_{pid}.jsonl"));
        std::fs::write(&multi_path, "{}\n".repeat(10_000).as_bytes())?;
        let multi_df = read_jsonl_dataframe(
            multi_path.to_str().expect("utf8 path"),
            None,
            false,
            DEFAULT_MAX_JSONL_BYTES,
        )?;
        drop(std::fs::remove_file(&multi_path));
        assert_eq!(multi_df.shape(), (10_000, 0));

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_single_row_structural_entry_amplification_rejected() -> Result<()> {
        // Single row with 1,000 array elements is only ~2 KiB on disk, but 1,002 * 256 = 256,512 B
        // exceeds a 64 KiB `max_decompressed_bytes` budget.
        let mut dense_row = String::from("{\"a\":[");
        for i in 0..1_000 {
            if i > 0 {
                dense_row.push(',');
            }
            dense_row.push('0');
        }
        dense_row.push_str("]}\n");

        assert!(prevalidate_jsonl_bytes_with_limit(dense_row.as_bytes(), false, 65_536).is_err());
        assert!(prevalidate_jsonl_bytes_with_limit(dense_row.as_bytes(), true, 65_536).is_err());
        assert!(
            query_jsonl_payload(
                "single_row_amp_strict",
                &dense_row,
                "max_decompressed_bytes=65536",
                "COUNT(*)",
            )
            .await
            .is_err(),
            "single-row structural amplification must be rejected under small max_decompressed_bytes"
        );
        assert!(
            query_jsonl_payload(
                "single_row_amp_lenient",
                &dense_row,
                "ignore_errors=true&max_decompressed_bytes=65536",
                "COUNT(*)",
            )
            .await
            .is_err(),
            "single-row structural amplification must also be rejected under ignore_errors=true"
        );

        // By contrast, a legitimate 1-row file with a large string (32 KiB) and only 2 keys
        // fits comfortably within the same 64 KiB `max_decompressed_bytes` budget.
        let large_str = "A".repeat(32_768);
        let legit_row = format!("{{\"id\": 1, \"body\": \"{large_str}\"}}\n");
        let rows = query_jsonl_payload(
            "single_row_large_string_ok",
            &legit_row,
            "max_decompressed_bytes=65536",
            "id, LENGTH(body)",
        )
        .await?;
        assert_eq!(rows, vec![vec![Value::I64(1), Value::U32(32_768)]]);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_leading_zero_exponents_accepted() -> Result<()> {
        assert!(has_safe_simd_json_exponent("1e+00000001"));
        assert!(has_safe_simd_json_exponent("1.5e-0000002"));
        assert!(has_safe_simd_json_exponent("1e+00000000"));
        assert!(has_safe_simd_json_exponent("1e-00000000"));
        assert!(has_safe_simd_json_exponent("1e+0000010000"));
        assert!(!has_safe_simd_json_exponent("1e+0000010001"));
        assert!(!has_safe_simd_json_exponent("1e-100000000000"));

        let payload = concat!(
            "{\"v\": 1e+00000001}\n",
            "{\"v\": 1.5e-0000002}\n",
            "{\"v\": 1e+00000000}\n",
        );
        let expected = vec![
            vec![Value::F64(10.0)],
            vec![Value::F64(0.015)],
            vec![Value::F64(1.0)],
        ];

        for (tag, params) in [
            ("lead_zero_exp_strict", ""),
            ("lead_zero_exp_infer", "infer_schema_length=2"),
            ("lead_zero_exp_lenient", "ignore_errors=true"),
        ] {
            let rows = query_jsonl_payload(tag, payload, params, "v").await?;
            assert_eq!(
                rows, expected,
                "{tag}: leading-zero exponents must parse cleanly"
            );
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_extreme_numbers_in_string_columns_and_extra_fields() -> Result<()> {
        let extreme_tokens = [
            ("overflow_f64", "1e309"),
            (
                "big_41_digit_int",
                "99999999999999999999999999999999999999999",
            ),
            ("huge_neg_exp", "1e-100000000000"),
        ];

        for (tag, token) in extreme_tokens {
            // 1. Inside a String column (string-first order): default strict & infer_schema_length=1 & 2.
            let str_first = format!("{{\"v\": \"ok\"}}\n{{\"v\": {token}}}\n");
            let expected_str_first = vec![
                vec![Value::String("ok".to_string())],
                vec![Value::String(token.to_string())],
            ];
            for (suffix, params) in [
                ("strict", ""),
                ("infer1", "infer_schema_length=1"),
                ("infer2", "infer_schema_length=2"),
                ("lenient", "ignore_errors=true"),
            ] {
                let rows =
                    query_jsonl_payload(&format!("{tag}_sf_{suffix}"), &str_first, params, "v")
                        .await?;
                assert_eq!(
                    rows, expected_str_first,
                    "{tag} ({suffix}): extreme number in String column must preserve raw token"
                );
            }

            // 2. Inside a String column (number-first order): default strict & infer_schema_length=2.
            let num_first = format!("{{\"v\": {token}}}\n{{\"v\": \"ok\"}}\n");
            let expected_num_first = vec![
                vec![Value::String(token.to_string())],
                vec![Value::String("ok".to_string())],
            ];
            for (suffix, params) in [("strict", ""), ("infer2", "infer_schema_length=2")] {
                let rows =
                    query_jsonl_payload(&format!("{tag}_nf_{suffix}"), &num_first, params, "v")
                        .await?;
                assert_eq!(
                    rows, expected_num_first,
                    "{tag} ({suffix}): number-first extreme number mixed with String must succeed"
                );
            }

            // 3. Standalone extreme number without a String column must still fail in strict mode.
            let standalone = format!("{{\"v\": {token}}}\n");
            assert!(
                query_jsonl_payload(&format!("{tag}_standalone"), &standalone, "", "v")
                    .await
                    .is_err(),
                "{tag}: standalone extreme number must still fail in strict mode"
            );

            // 4. Inside an ignored extra field with infer_schema_length=1 in strict mode.
            let extra_field = format!("{{\"id\": 1}}\n{{\"id\": 2, \"extra\": {token}}}\n");
            let extra_rows = query_jsonl_payload(
                &format!("{tag}_extra_field"),
                &extra_field,
                "infer_schema_length=1",
                "id",
            )
            .await?;
            assert_eq!(
                extra_rows,
                vec![vec![Value::I64(1)], vec![Value::I64(2)]],
                "{tag}: extreme number in ignored extra field must succeed in strict mode"
            );
        }

        Ok(())
    }

    fn build_nested_struct_row(
        depth: usize,
        leaf_count: usize,
        leaf_key_len: usize,
        leaf_value_json: &str,
    ) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        for d in 0..depth {
            write!(out, "{{\"n{d}\":").expect("write");
        }
        out.push('{');
        for i in 0..leaf_count {
            if i > 0 {
                out.push(',');
            }
            let prefix = format!("k{i:03}_");
            let pad_len = leaf_key_len.saturating_sub(prefix.len());
            out.push('"');
            out.push_str(&prefix);
            for _ in 0..pad_len {
                out.push('x');
            }
            out.push_str("\":");
            out.push_str(leaf_value_json);
        }
        out.push('}');
        for _ in 0..depth {
            out.push('}');
        }
        out.push('\n');
        out
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_multi_batch_nested_schema_compaction_and_budget() -> Result<()> {
        let pid = std::process::id();

        // 1. Single-row deep nested struct whose per-chunk Arrow schema footprint exceeds a
        //    tight `max_decompressed_bytes` budget is rejected immediately in prevalidation.
        let deep_row = build_nested_struct_row(40, 200, 64, "1");
        assert!(deep_row.len() < 32_768);
        assert!(prevalidate_jsonl_bytes_with_limit(deep_row.as_bytes(), false, 65_536).is_err());
        assert!(prevalidate_jsonl_bytes_with_limit(deep_row.as_bytes(), true, 65_536).is_err());
        assert!(
            query_jsonl_payload(
                "deep_schema_tight_strict",
                &deep_row,
                "max_decompressed_bytes=65536",
                "COUNT(*)",
            )
            .await
            .is_err()
        );
        assert!(
            query_jsonl_payload(
                "deep_schema_tight_lenient",
                &deep_row,
                "ignore_errors=true&max_decompressed_bytes=65536",
                "COUNT(*)",
            )
            .await
            .is_err()
        );

        // 2. Multi-batch nested struct with many padded `{   }` lines compacts all chunks
        //    down to a single chunk (`n_chunks == 1`), avoiding multi-chunk Arrow schema
        //    metadata amplification.
        let mut padded_nested = build_nested_struct_row(20, 40, 32, "1");
        let padded_empty = format!("{{{}}}\n", " ".repeat(4_096));
        for _ in 0..40 {
            padded_nested.push_str(&padded_empty);
        }
        let budget_bytes = 2 * 1024 * 1024;
        let pre =
            prevalidate_jsonl_bytes_with_limit(padded_nested.as_bytes(), false, budget_bytes)?;
        let budget = JsonlBatchBudget::from_prevalidated(budget_bytes, &pre);
        assert!(
            !fits_in_single_batch(&pre.valid_ranges, budget),
            "padded nested payload must span multiple batches"
        );

        let path = std::env::temp_dir().join(format!("rsql_jsonl_nested_compact_{pid}.jsonl"));
        std::fs::write(&path, padded_nested.as_bytes())?;
        let path_str = path.to_str().expect("utf8 path");
        for (infer_len, ignore_errors) in
            [(None, false), (NonZeroUsize::new(1), false), (None, true)]
        {
            let df = read_jsonl_dataframe(path_str, infer_len, ignore_errors, budget_bytes)?;
            assert_eq!(df.height(), 41);
            assert_eq!(
                df.first_col_n_chunks(),
                1,
                "merge stack must compact multi-batch nested struct to 1 chunk"
            );
        }
        drop(std::fs::remove_file(&path));

        // 3. Nested struct inside a List with many empty `{}` rows across batches under a tight
        //    budget is rejected when schema + data exceed budget, and compacts to 1 chunk when
        //    within budget.
        let list_nested_head = format!(
            "{{\"a\":[{}]}}\n",
            build_nested_struct_row(15, 30, 32, "1").trim_end()
        );
        let mut list_nested = list_nested_head;
        for _ in 0..30 {
            list_nested.push_str(&padded_empty);
        }
        assert!(
            query_jsonl_payload(
                "list_nested_tight_reject",
                &list_nested,
                "max_decompressed_bytes=163840",
                "COUNT(*)",
            )
            .await
            .is_err()
        );

        let list_path =
            std::env::temp_dir().join(format!("rsql_jsonl_list_nested_compact_{pid}.jsonl"));
        std::fs::write(&list_path, list_nested.as_bytes())?;
        let list_df = read_jsonl_dataframe(
            list_path.to_str().expect("utf8 path"),
            None,
            false,
            budget_bytes,
        )?;
        drop(std::fs::remove_file(&list_path));
        assert_eq!(list_df.height(), 31);
        assert_eq!(list_df.first_col_n_chunks(), 1);

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_spaced_multi_key_objects_in_skip_value_span() -> Result<()> {
        let spaced_obj = "{\"a\": 1, \"b\": 2, \"c\": {\"d\": 3, \"e\": 4}}";

        // 1. Mixed String + spaced multi-key Object in strict and lenient modes.
        let str_obj = format!("{{\"x\": \"ok\"}}\n{{\"x\": {spaced_obj}}}\n");
        let expected_str_obj = vec![
            vec![Value::String("ok".to_string())],
            vec![Value::String(spaced_obj.to_string())],
        ];
        for (tag, params) in [
            ("spaced_str_obj_strict", ""),
            ("spaced_str_obj_infer2", "infer_schema_length=2"),
            ("spaced_str_obj_lenient", "ignore_errors=true"),
        ] {
            let rows = query_jsonl_payload(tag, &str_obj, params, "x").await?;
            assert_eq!(rows, expected_str_obj, "{tag}");
        }

        // 2. Extra ignored field containing a spaced multi-key Object under infer_schema_length=1.
        let extra_field = format!("{{\"id\": 1}}\n{{\"id\": 2, \"extra\": {spaced_obj}}}\n");
        for (tag, params) in [
            ("spaced_extra_strict", "infer_schema_length=1"),
            (
                "spaced_extra_lenient",
                "ignore_errors=true&infer_schema_length=1",
            ),
        ] {
            let rows = query_jsonl_payload(tag, &extra_field, params, "id").await?;
            assert_eq!(
                rows,
                vec![vec![Value::I64(1)], vec![Value::I64(2)]],
                "{tag}"
            );
        }

        // 3. Mixed List + spaced multi-key Object with ignore_errors=true.
        let list_obj = format!("{{\"a\": [1, 2]}}\n{{\"a\": {spaced_obj}}}\n");
        let list_rows = query_jsonl_payload(
            "spaced_list_obj_lenient",
            &list_obj,
            "ignore_errors=true",
            "a",
        )
        .await?;
        assert_eq!(
            list_rows,
            vec![
                vec![Value::String("[1, 2]".to_string())],
                vec![Value::String(spaced_obj.to_string())],
            ]
        );

        // 4. Type mismatch (Int64 vs spaced multi-key Object) with ignore_errors=true&infer_schema_length=1.
        let mismatch = format!("{{\"id\": 1}}\n{{\"id\": {spaced_obj}}}\n");
        let mismatch_rows = query_jsonl_payload(
            "spaced_mismatch_lenient",
            &mismatch,
            "ignore_errors=true&infer_schema_length=1",
            "id",
        )
        .await?;
        assert_eq!(mismatch_rows, vec![vec![Value::I64(1)], vec![Value::Null]]);

        // 5. Over-budget incremental schema inference skipping a spaced multi-key Object in a String column.
        let large_key = format!("k{}", "a".repeat(2_047));
        let mut over_budget =
            format!("{{\"{large_key}\": 1, \"v\": \"ok\"}}\n{{\"v\": {spaced_obj}}}\n");
        for _ in 0..10_000 {
            over_budget.push_str("{}\n");
        }
        let pre = prevalidate_jsonl_bytes(over_budget.as_bytes(), false)?;
        assert_eq!(pre.valid_ranges.len(), 10_002);
        for (tag, params) in [
            ("spaced_over_budget_strict", ""),
            ("spaced_over_budget_lenient", "ignore_errors=true"),
        ] {
            let rows = query_jsonl_payload(tag, &over_budget, params, "v").await?;
            assert_eq!(rows.len(), 10_002, "{tag}");
            assert_eq!(rows.first(), Some(&vec![Value::String("ok".to_string())]));
            assert_eq!(
                rows.get(1),
                Some(&vec![Value::String(spaced_obj.to_string())])
            );
        }

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_utf8view_nested_struct_amplification_bounded() -> Result<()> {
        let pid = std::process::id();

        // 1. Original 255-key nested empty-string Utf8View amplification (~30.6 MiB View buffers
        //    from ~25 KiB on disk) must be rejected cleanly under 64 KiB budget.
        let mut wide_utf8 = build_nested_struct_row(1, 255, 4, "\"\"");
        for _ in 0..7_500 {
            wide_utf8.push_str("{}\n");
        }
        assert!(wide_utf8.len() < 65_536);
        assert!(prevalidate_jsonl_bytes_with_limit(wide_utf8.as_bytes(), false, 65_536).is_err());
        assert!(prevalidate_jsonl_bytes_with_limit(wide_utf8.as_bytes(), true, 65_536).is_err());
        assert!(
            query_jsonl_payload(
                "utf8view_255_strict",
                &wide_utf8,
                "max_decompressed_bytes=65536",
                "COUNT(*)",
            )
            .await
            .is_err()
        );
        assert!(
            query_jsonl_payload(
                "utf8view_255_lenient",
                &wide_utf8,
                "ignore_errors=true&max_decompressed_bytes=65536",
                "COUNT(*)",
            )
            .await
            .is_err()
        );

        // 2. Smaller 16-key nested empty-string struct whose schema easily fits in 64 KiB
        //    (~5.5 KiB schema) still fails when 1,000 `{}` rows amplify Utf8View View slots
        //    to ~256 KiB; and `effective_dataframe_size` accounts for nested Utf8View slots.
        let mut small_struct_many_rows = build_nested_struct_row(1, 16, 4, "\"\"");
        for _ in 0..1_000 {
            small_struct_many_rows.push_str("{}\n");
        }
        assert!(small_struct_many_rows.len() < 8_192);
        assert!(
            query_jsonl_payload(
                "utf8view_16_reject_strict",
                &small_struct_many_rows,
                "max_decompressed_bytes=65536",
                "COUNT(*)",
            )
            .await
            .is_err()
        );
        assert!(
            query_jsonl_payload(
                "utf8view_16_reject_lenient",
                &small_struct_many_rows,
                "ignore_errors=true&max_decompressed_bytes=65536",
                "COUNT(*)",
            )
            .await
            .is_err()
        );

        let mut medium_struct = build_nested_struct_row(1, 16, 4, "\"\"");
        for _ in 0..200 {
            medium_struct.push_str("{}\n");
        }
        let struct_path =
            std::env::temp_dir().join(format!("rsql_jsonl_utf8view_measure_{pid}.jsonl"));
        std::fs::write(&struct_path, medium_struct.as_bytes())?;
        let struct_df = read_jsonl_dataframe(
            struct_path.to_str().expect("utf8 path"),
            None,
            false,
            1_048_576,
        )?;
        drop(std::fs::remove_file(&struct_path));
        assert_eq!(struct_df.height(), 201);
        assert!(
            effective_dataframe_size(&struct_df, 0) >= 201 * 16 * UTF8_VIEW_SLOT_BYTES,
            "effective_dataframe_size must count 16-byte Utf8View slots inside nested Struct"
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_utf8view_list_amplification_bounded() -> Result<()> {
        let pid = std::process::id();

        // 1. List<String> empty-string amplification: 200 rows x 100 empty strings = 20,000
        //    Utf8View View slots (320 KiB) from ~63 KiB on disk.
        let mut list_row = String::from("{\"a\":[");
        for i in 0..100 {
            if i > 0 {
                list_row.push(',');
            }
            list_row.push_str("\"\"");
        }
        list_row.push_str("]}\n");
        let list_payload = list_row.repeat(200);
        assert!(list_payload.len() < 65_536);
        assert!(
            query_jsonl_payload(
                "utf8view_list_reject",
                &list_payload,
                "max_decompressed_bytes=65536",
                "COUNT(*)",
            )
            .await
            .is_err()
        );

        let list_path =
            std::env::temp_dir().join(format!("rsql_jsonl_utf8view_list_measure_{pid}.jsonl"));
        std::fs::write(&list_path, list_payload.as_bytes())?;
        let list_df = read_jsonl_dataframe(
            list_path.to_str().expect("utf8 path"),
            None,
            false,
            1_048_576,
        )?;
        drop(std::fs::remove_file(&list_path));
        assert!(
            effective_dataframe_size(&list_df, 0) >= 20_000 * UTF8_VIEW_SLOT_BYTES,
            "effective_dataframe_size must count 16-byte Utf8View slots inside List<String>"
        );

        // 2. Single-row List<Struct<String>> amplification (201 elements x 64 empty strings
        //    = ~205 KiB of Utf8View View slots) rejected in prevalidation under 64 KiB budget.
        let elem_head = build_nested_struct_row(0, 64, 4, "\"\"");
        let mut single_row_list = format!("{{\"a\":[{}", elem_head.trim_end());
        for _ in 0..200 {
            single_row_list.push_str(",{}");
        }
        single_row_list.push_str("]}\n");
        assert!(
            prevalidate_jsonl_bytes_with_limit(single_row_list.as_bytes(), false, 65_536).is_err()
        );
        assert!(
            prevalidate_jsonl_bytes_with_limit(single_row_list.as_bytes(), true, 65_536).is_err()
        );

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_string_column_number_formatting_consistent_across_batches() -> Result<()> {
        // Single-batch strict, infer_schema_length=1, and lenient modes all preserve exact raw
        // JSON tokens for numbers and booleans inside String columns.
        let single_batch = "{\"v\": \"ok\"}\n{\"v\": 1.00}\n{\"v\": 1e5}\n{\"v\": true}\n";
        let expected = vec![
            vec![Value::String("ok".to_string())],
            vec![Value::String("1.00".to_string())],
            vec![Value::String("1e5".to_string())],
            vec![Value::String("true".to_string())],
        ];
        for (tag, params) in [
            ("str_num_fmt_strict", ""),
            ("str_num_fmt_infer1", "infer_schema_length=1"),
            ("str_num_fmt_lenient", "ignore_errors=true"),
        ] {
            let rows = query_jsonl_payload(tag, single_batch, params, "v").await?;
            assert_eq!(rows, expected, "{tag}");
        }

        // Multi-batch: batch 0 has `1.00` without any `{}` object, while batch 1 has `1.00`
        // alongside `{}` — both batches must produce `"1.00"` identically.
        let pad = " ".repeat(2_048);
        let pad_row = format!("{{\"v\": \"pad\"}}{pad}\n");
        let mut multi_batch = format!("{{\"v\": \"ok\"}}\n{{\"v\": 1.00}}{pad}\n");
        for _ in 0..8 {
            multi_batch.push_str(&pad_row);
        }
        multi_batch.push_str("{\"v\": 1.00}\n{\"v\": {\"k\": 1}}\n");
        let rows = query_jsonl_payload(
            "str_num_fmt_multi_batch",
            &multi_batch,
            "max_decompressed_bytes=524288",
            "v",
        )
        .await?;
        assert_eq!(rows.get(1), Some(&vec![Value::String("1.00".to_string())]));
        assert_eq!(rows.get(10), Some(&vec![Value::String("1.00".to_string())]));
        assert_eq!(
            rows.get(11),
            Some(&vec![Value::String("{\"k\": 1}".to_string())])
        );

        Ok(())
    }

    fn assert_arrow_variadic_buffers_compacted(array: &ArrayRef, dtype: &DataType) {
        match dtype {
            DataType::String => {
                let binview = array
                    .as_any()
                    .downcast_ref::<ArrowUtf8ViewArray>()
                    .expect("Utf8ViewArray");
                assert!(
                    binview.data_buffers().len() <= 1,
                    "expected at most 1 compacted variadic buffer, got {}",
                    binview.data_buffers().len()
                );
            }
            DataType::Struct(fields) => {
                if !fields.is_empty() {
                    let struct_arr = array
                        .as_any()
                        .downcast_ref::<ArrowStructArray>()
                        .expect("StructArray");
                    for (child, field) in struct_arr.values().iter().zip(fields.iter()) {
                        assert_arrow_variadic_buffers_compacted(child, &field.dtype);
                    }
                }
            }
            DataType::List(inner) => {
                let list_arr = array
                    .as_any()
                    .downcast_ref::<LargeListArray>()
                    .expect("LargeListArray");
                assert_arrow_variadic_buffers_compacted(list_arr.values(), inner);
            }
            _ => {}
        }
    }

    fn read_jsonl_payload_df(
        tag: &str,
        payload: &str,
        infer_schema_length: Option<NonZeroUsize>,
        ignore_errors: bool,
        max_bytes: u64,
    ) -> Result<DataFrame> {
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("rsql_jsonl_{tag}_{pid}.jsonl"));
        std::fs::write(&path, payload.as_bytes())?;
        let res = read_jsonl_dataframe(
            path.to_str().expect("utf8 path"),
            infer_schema_length,
            ignore_errors,
            max_bytes,
        );
        drop(std::fs::remove_file(&path));
        res
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_utf8view_multi_batch_variadic_buffer_compaction() -> Result<()> {
        use std::fmt::Write as _;

        // 1. Small 1 MiB budget: 32 top-level String columns + nested Struct with 16 String fields
        //    + List<String> column, each holding >12-byte strings across many batches.
        let mut small_payload = String::new();
        let rows_small = 30usize;
        for row_idx in 0..rows_small {
            small_payload.push('{');
            for col in 0..32 {
                write!(
                    small_payload,
                    "\"c{col}\":\"row{row_idx:03}_col{col:02}_abcdef\","
                )
                .expect("write");
            }
            small_payload.push_str("\"nested\":{");
            for field in 0..16 {
                if field > 0 {
                    small_payload.push(',');
                }
                write!(
                    small_payload,
                    "\"n{field}\":\"nest{row_idx:03}_{field:02}_xyz123\""
                )
                .expect("write");
            }
            writeln!(
                small_payload,
                "}},\"tags\":[\"tag{row_idx:03}_long_string_val\"]}}"
            )
            .expect("write");
        }
        let budget_1mib = 1_048_576u64;
        let pre_small =
            prevalidate_jsonl_bytes_with_limit(small_payload.as_bytes(), false, budget_1mib)?;
        let batch_budget_1mib = JsonlBatchBudget::from_prevalidated(budget_1mib, &pre_small);
        assert!(!fits_in_single_batch(
            &pre_small.valid_ranges,
            batch_budget_1mib
        ));
        let df_small = read_jsonl_payload_df(
            "utf8view_compact_1mib",
            &small_payload,
            None,
            false,
            budget_1mib,
        )?;
        assert_eq!(df_small.height(), rows_small);
        assert_eq!(df_small.first_col_n_chunks(), 1);
        for series in df_small.materialized_column_iter() {
            for chunk in series.chunks() {
                assert_arrow_variadic_buffers_compacted(chunk, series.dtype());
            }
        }
        let queried = query_jsonl_payload(
            "utf8view_compact_1mib_query",
            &small_payload,
            "max_decompressed_bytes=1048576",
            "c0, c31",
        )
        .await?;
        assert_eq!(
            queried.first(),
            Some(&vec![
                Value::String("row000_col00_abcdef".to_string()),
                Value::String("row000_col31_abcdef".to_string()),
            ])
        );
        assert_eq!(
            queried.last(),
            Some(&vec![
                Value::String("row029_col00_abcdef".to_string()),
                Value::String("row029_col31_abcdef".to_string()),
            ])
        );
        Ok(())
    }

    #[test]
    fn test_jsonl_utf8view_multi_batch_variadic_buffer_compaction_wide_budget() -> Result<()> {
        use std::fmt::Write as _;

        // Larger 4 MiB budget: 200 string columns across many batches (uncompacted would retain
        // tens of MiB, whereas compacted stays strictly under 4 MiB with 1 variadic buffer).
        let mut wide_payload = String::new();
        let rows_wide = 50usize;
        for row_idx in 0..rows_wide {
            wide_payload.push('{');
            for col in 0..200 {
                if col > 0 {
                    wide_payload.push(',');
                }
                write!(
                    wide_payload,
                    "\"k{col:03}\":\"r{row_idx:03}_c{col:03}_longval\""
                )
                .map_err(|error| Error::io(error.to_string()))?;
            }
            wide_payload.push_str("}\n");
        }
        let budget_4mib = 4 * 1_048_576u64;
        let pre_wide =
            prevalidate_jsonl_bytes_with_limit(wide_payload.as_bytes(), false, budget_4mib)?;
        let batch_budget_4mib = JsonlBatchBudget::from_prevalidated(budget_4mib, &pre_wide);
        assert!(!fits_in_single_batch(
            &pre_wide.valid_ranges,
            batch_budget_4mib
        ));
        let df_wide = read_jsonl_payload_df(
            "utf8view_compact_4mib",
            &wide_payload,
            None,
            false,
            budget_4mib,
        )?;
        assert_eq!(df_wide.height(), rows_wide);
        assert_eq!(df_wide.first_col_n_chunks(), 1);
        assert!(
            effective_dataframe_size(&df_wide, pre_wide.per_chunk_schema_bytes()) <= 4 * 1_048_576
        );
        for series in df_wide.materialized_column_iter() {
            for chunk in series.chunks() {
                assert_arrow_variadic_buffers_compacted(chunk, series.dtype());
            }
        }
        Ok(())
    }

    #[test]
    fn test_jsonl_uncounted_variadic_buffer_accounting_and_compaction() -> Result<()> {
        let schema = Arc::new(Schema::from_iter([Field::new(
            "s".into(),
            DataType::String,
        )]));
        let mut raw_acc = JsonReader::new(Cursor::new(
            b"[{\"s\":\"aaaaaaaaaaaaa\"},{\"s\":\"bbbbbbbbbbbbb\"}]".to_vec(),
        ))
        .with_json_format(JsonFormat::Json)
        .with_schema(Arc::clone(&schema))
        .finish()
        .map_err(|error| Error::io(error.to_string()))?;
        for _ in 0..9 {
            let next = JsonReader::new(Cursor::new(
                b"[{\"s\":\"aaaaaaaaaaaaa\"},{\"s\":\"bbbbbbbbbbbbb\"}]".to_vec(),
            ))
            .with_json_format(JsonFormat::Json)
            .with_schema(Arc::clone(&schema))
            .finish()
            .map_err(|error| Error::io(error.to_string()))?;
            raw_acc
                .vstack_mut_owned(next)
                .map_err(|error| Error::io(error.to_string()))?;
        }
        raw_acc.rechunk_mut();
        let uncompacted_size = effective_dataframe_size(&raw_acc, 0);
        let raw_bufs = raw_acc
            .materialized_column_iter()
            .next()
            .and_then(|s| s.chunks().first())
            .and_then(|c| c.as_any().downcast_ref::<ArrowUtf8ViewArray>())
            .map_or(0, |arr| arr.data_buffers().len());
        assert!(
            raw_bufs > 1,
            "Polars rechunk_mut should retain multiple uncompacted variadic buffers"
        );
        assert!(
            uncompacted_size >= raw_bufs * UTF8_VIEW_BLOCK_SIZE,
            "effective_dataframe_size ({uncompacted_size}) must bill 8 KiB per uncompacted buffer ({raw_bufs})"
        );
        let compacted = compact_dataframe_variadic_buffers(raw_acc, true)?;
        let compacted_bufs = compacted
            .materialized_column_iter()
            .next()
            .and_then(|s| s.chunks().first())
            .and_then(|c| c.as_any().downcast_ref::<ArrowUtf8ViewArray>())
            .map_or(0, |arr| arr.data_buffers().len());
        assert_eq!(compacted_bufs, 1);
        assert!(effective_dataframe_size(&compacted, 0) < uncompacted_size);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_single_batch_long_string_variadic_budget_rejected() {
        use std::fmt::Write as _;

        let budget_64kib = 65_536u64;

        // 1. 160 columns with 13-byte (>12) strings under 64 KiB rejected in prevalidation
        //    before JsonReader::finish can allocate 160 * 8 KiB = 1.25 MiB.
        let mut long_cols = String::from("{");
        for i in 0..160 {
            if i > 0 {
                long_cols.push(',');
            }
            write!(long_cols, "\"k{i}\":\"aaaaaaaaaaaaa\"").expect("write");
        }
        long_cols.push_str("}\n");
        assert!(long_cols.len() < 8_192);
        assert!(
            prevalidate_jsonl_bytes_with_limit(long_cols.as_bytes(), false, budget_64kib).is_err()
        );
        assert!(
            prevalidate_jsonl_bytes_with_limit(long_cols.as_bytes(), true, budget_64kib).is_err()
        );
        assert!(
            query_jsonl_payload(
                "long_str_160_strict",
                &long_cols,
                "max_decompressed_bytes=65536",
                "COUNT(*)",
            )
            .await
            .is_err()
        );
        assert!(
            query_jsonl_payload(
                "long_str_160_lenient",
                &long_cols,
                "ignore_errors=true&max_decompressed_bytes=65536",
                "COUNT(*)",
            )
            .await
            .is_err()
        );

        // 2. 20 List<String> columns with 13-byte elements under 64 KiB rejected in prevalidation.
        let mut long_lists = String::from("{");
        for i in 0..20 {
            if i > 0 {
                long_lists.push(',');
            }
            write!(long_lists, "\"a{i}\":[\"aaaaaaaaaaaaa\"]").expect("write");
        }
        long_lists.push_str("}\n");
        assert!(
            prevalidate_jsonl_bytes_with_limit(long_lists.as_bytes(), false, budget_64kib).is_err()
        );

        // 3. Mixed non-string (>12 raw bytes) + short string (1 byte) across 20 columns rejected.
        let mut mixed_long = String::from("{");
        let mut mixed_short = String::from("{");
        for i in 0..20 {
            if i > 0 {
                mixed_long.push(',');
                mixed_short.push(',');
            }
            write!(mixed_long, "\"m{i}\":[1,2,3,4,5,6,7]").expect("write");
            write!(mixed_short, "\"m{i}\":\"a\"").expect("write");
        }
        mixed_long.push_str("}\n");
        mixed_short.push_str("}\n");
        let mixed_payload = format!("{mixed_long}{mixed_short}");
        assert!(
            prevalidate_jsonl_bytes_with_limit(mixed_payload.as_bytes(), false, budget_64kib)
                .is_err()
        );
    }

    #[test]
    fn test_jsonl_inline_strings_and_rollback_pass_tight_variadic_budget() -> Result<()> {
        use std::fmt::Write as _;

        let budget_64kib = 65_536u64;

        // 1. 32 columns with 12-byte (<=12 inline) strings under 64 KiB SUCCEED with 0 variadic buffers.
        let mut inline_cols = String::from("{");
        for i in 0..32 {
            if i > 0 {
                inline_cols.push(',');
            }
            write!(inline_cols, "\"k{i}\":\"aaaaaaaaaaaa\"")
                .map_err(|error| Error::io(error.to_string()))?;
        }
        inline_cols.push_str("}\n");
        let inline_df =
            read_jsonl_payload_df("inline_str_32_ok", &inline_cols, None, false, budget_64kib)?;
        assert_eq!(inline_df.shape(), (1, 32));
        for series in inline_df.materialized_column_iter() {
            let empty_bufs = series
                .chunks()
                .first()
                .and_then(|c| c.as_any().downcast_ref::<ArrowUtf8ViewArray>())
                .is_some_and(|arr| arr.data_buffers().is_empty());
            assert!(
                empty_bufs,
                "12-byte strings must stay inline with zero variadic buffers"
            );
        }

        // 2. Escaped JSON string decoding to <=12 UTF-8 bytes (`\u0041` x 3 = 3 bytes) succeeds.
        let mut escaped_inline = String::from("{");
        for i in 0..32 {
            if i > 0 {
                escaped_inline.push(',');
            }
            write!(escaped_inline, "\"e{i}\":\"\\u0041\\u0041\\u0041\"")
                .map_err(|error| Error::io(error.to_string()))?;
        }
        escaped_inline.push_str("}\n");
        assert!(
            prevalidate_jsonl_bytes_with_limit(escaped_inline.as_bytes(), false, budget_64kib)
                .is_ok()
        );

        // 3. Corrupted line rollback under ignore_errors=true does not leak long_string_fields.
        let mut rollback_payload = String::from("{");
        for i in 0..5 {
            write!(rollback_payload, "\"bad{i}\":\"aaaaaaaaaaaaa\",")
                .map_err(|error| Error::io(error.to_string()))?;
        }
        rollback_payload.push_str("BROKEN\n{");
        for i in 0..5 {
            if i > 0 {
                rollback_payload.push(',');
            }
            write!(rollback_payload, "\"ok{i}\":\"bbbbbbbbbbbbb\"")
                .map_err(|error| Error::io(error.to_string()))?;
        }
        rollback_payload.push_str("}\n");
        let rollback_df = read_jsonl_payload_df(
            "long_str_rollback_ok",
            &rollback_payload,
            None,
            true,
            budget_64kib,
        )?;
        assert_eq!(rollback_df.shape(), (1, 5));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_jsonl_schema_inference_consistent_across_small_and_large_inputs() -> Result<()> {
        let large_key = format!("pad_{}", "x".repeat(2_040));
        let pad_rows = format!("{{\"{large_key}\": 1}}\n{}", "{}\n".repeat(5_000));

        // 1. Strict `{"a": [[1, 2], "text"]}` -> List(String) at both small and large scales.
        let list_str_small = "{\"a\": [[1, 2], \"text\"]}\n";
        let list_str_large = format!("{list_str_small}{pad_rows}");
        for (tag, payload) in [
            ("cons_list_str_small", list_str_small),
            ("cons_list_str_large", &list_str_large),
        ] {
            let rows = query_jsonl_payload(tag, payload, "", "a").await?;
            assert_eq!(
                rows.first(),
                Some(&vec![Value::Array(vec![
                    Value::String("[1, 2]".to_string()),
                    Value::String("text".to_string()),
                ])]),
                "{tag}"
            );
        }

        // 2. Strict `{"a": [1, 10000000000000000000]}` -> List(Int128) and
        //    `{"a": [1.5, 10000000000000000000]}` -> List(Float64) at both scales.
        for (label, line, expected_dt) in [
            (
                "list_i128",
                "{\"a\": [1, 10000000000000000000]}\n",
                DataType::List(Box::new(DataType::Int128)),
            ),
            (
                "list_f64",
                "{\"a\": [1.5, 10000000000000000000]}\n",
                DataType::List(Box::new(DataType::Float64)),
            ),
        ] {
            let large = format!("{line}{pad_rows}");
            for (suffix, payload) in [("small", line), ("large", large.as_str())] {
                let df = read_jsonl_payload_df(
                    &format!("cons_{label}_{suffix}"),
                    payload,
                    None,
                    false,
                    DEFAULT_MAX_JSONL_BYTES,
                )?;
                assert_eq!(df.schema().get("a"), Some(&expected_dt), "{label}_{suffix}");
            }
        }

        // 3. Strict incompatible list mixes (`[{"x": 1}, 1]` and `[1.5, true]`) fail consistently.
        for (label, line) in [
            ("struct_int", "{\"a\": [{\"x\": 1}, 1]}\n"),
            ("float_bool", "{\"a\": [1.5, true]}\n"),
        ] {
            let large = format!("{line}{pad_rows}");
            assert!(
                query_jsonl_payload(&format!("cons_{label}_small"), line, "", "a")
                    .await
                    .is_err()
            );
            assert!(
                query_jsonl_payload(&format!("cons_{label}_large"), &large, "", "a")
                    .await
                    .is_err()
            );
        }

        // 4. Lenient `{"a": {"k": 1}}\n{"a": 2}\n` and `{"v": 1.5}\n{"v": 1e-4294967296}\n`
        //    widen consistently to String at both small and large scales.
        for (label, col, line, expected) in [
            (
                "lenient_obj_int",
                "a",
                "{\"a\": {\"k\": 1}}\n{\"a\": 2}\n",
                [
                    vec![Value::String("{\"k\": 1}".to_string())],
                    vec![Value::String("2".to_string())],
                ],
            ),
            (
                "lenient_exp",
                "v",
                "{\"v\": 1.5}\n{\"v\": 1e-4294967296}\n",
                [
                    vec![Value::String("1.5".to_string())],
                    vec![Value::String("1e-4294967296".to_string())],
                ],
            ),
        ] {
            let large = format!("{line}{pad_rows}");
            for (suffix, payload) in [("small", line), ("large", large.as_str())] {
                let rows = query_jsonl_payload(
                    &format!("cons_{label}_{suffix}"),
                    payload,
                    "ignore_errors=true",
                    col,
                )
                .await?;
                assert_eq!(rows.get(..2), Some(expected.as_slice()), "{label}_{suffix}");
            }
        }
        Ok(())
    }

    #[test]
    fn test_jsonl_merge_stack_two_batches_fitting_combined_budget() -> Result<()> {
        let schema = Arc::new(Schema::from_iter([Field::new(
            "id".into(),
            DataType::Int64,
        )]));
        let batch0 = parse_json_array_batch(
            b"[{\"id\":1},{\"id\":2},{\"id\":3}]".to_vec(),
            Arc::clone(&schema),
        )?;
        let batch1 = parse_json_array_batch(
            b"[{\"id\":4},{\"id\":5},{\"id\":6}]".to_vec(),
            Arc::clone(&schema),
        )?;

        // Per-chunk schema bytes dominate so batch0 + batch1 separately exceed max_bytes
        // (~500 KiB > 400 KiB), while their merged single-chunk DataFrame fits (~250 KiB <= 400 KiB).
        let per_chunk_schema_bytes = 250_000usize;
        let max_bytes = 400_000u64;
        let max_bytes_usize = 400_000usize;
        let b0_size = effective_dataframe_size(&batch0, per_chunk_schema_bytes);
        let b1_size = effective_dataframe_size(&batch1, per_chunk_schema_bytes);
        assert!(b0_size + b1_size > max_bytes_usize);

        let mut stack = DataFrameMergeStack::new(per_chunk_schema_bytes, max_bytes);
        stack.push(batch0)?;
        stack.check_can_accept_next_batch()?;
        stack.push(batch1)?;
        let merged = stack.finish()?;
        assert_eq!(merged.height(), 6);
        assert_eq!(merged.first_col_n_chunks(), 1);
        assert!(effective_dataframe_size(&merged, per_chunk_schema_bytes) <= max_bytes_usize);

        // Merging a batch that actually pushes the combined single-chunk size over max_bytes fails.
        let big_rows = format!(
            "[{}]",
            (0..20_000)
                .map(|i| format!("{{\"id\":{i}}}"))
                .collect::<Vec<_>>()
                .join(",")
        );
        let big0 = parse_json_array_batch(big_rows.as_bytes().to_vec(), Arc::clone(&schema))?;
        let big1 = parse_json_array_batch(big_rows.into_bytes(), schema)?;
        let mut tight_stack = DataFrameMergeStack::new(0, max_bytes);
        tight_stack.push(big0)?;
        assert!(
            tight_stack.push(big1).is_err(),
            "combined single-chunk DataFrame exceeding max_bytes must be rejected"
        );
        Ok(())
    }
}
