use crate::columnar::{
    BoolColumn, BytesColumn, ColumnBatch, ColumnData, DynamicColumn, NullBuffer, StrColumn,
};
use crate::error::{Error, Result};
use crate::row::{FromSql, Row};
use crate::schema::{DataType, ResultSchema};
use crate::value::{Value, ValueRef};
use jiff::civil::{Date, DateTime, Time};
use rust_decimal::Decimal;
use std::sync::Arc;
use uuid::Uuid;

/// Compact, contiguous typed storage for a single column inside a [`ColumnChunk`].
///
/// Strings and blobs are packed into a single contiguous arena per chunk (1 allocation per column
/// per chunk instead of 1 allocation per cell), enabling zero-copy [`ColumnBatch`] and [`Row`]
/// views with strictly bounded memory.
#[derive(Debug)]
pub enum ColumnBuffer {
    /// All-null / uninitialized column retaining its target chunk capacity for specialization.
    Null {
        /// Number of rows pushed so far.
        len: usize,
        /// Target capacity to pre-allocate upon first non-null value.
        capacity: usize,
    },
    /// Boolean column.
    Bool {
        /// Values (`false` placeholder on null rows).
        values: Vec<bool>,
        /// Optional validity mask (`true` = valid, `false` = null). Only allocated once a null is seen.
        nulls: Option<Vec<bool>>,
    },
    /// Signed 8-bit integer column.
    I8 {
        /// Values.
        values: Vec<i8>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Signed 16-bit integer column.
    I16 {
        /// Values.
        values: Vec<i16>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Signed 32-bit integer column.
    I32 {
        /// Values.
        values: Vec<i32>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Signed 64-bit integer column.
    I64 {
        /// Values.
        values: Vec<i64>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Signed 128-bit integer column.
    I128 {
        /// Values.
        values: Vec<i128>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Unsigned 8-bit integer column.
    U8 {
        /// Values.
        values: Vec<u8>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Unsigned 16-bit integer column.
    U16 {
        /// Values.
        values: Vec<u16>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Unsigned 32-bit integer column.
    U32 {
        /// Values.
        values: Vec<u32>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Unsigned 64-bit integer column.
    U64 {
        /// Values.
        values: Vec<u64>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Unsigned 128-bit integer column.
    U128 {
        /// Values.
        values: Vec<u128>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// 32-bit float column.
    F32 {
        /// Values.
        values: Vec<f32>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// 64-bit float column.
    F64 {
        /// Values.
        values: Vec<f64>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Packed UTF-8 string arena.
    Str {
        /// Contiguous UTF-8 bytes for all rows in the chunk.
        data: String,
        /// `len + 1` byte offsets into `data`.
        offsets: Vec<usize>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Packed raw UTF-8 JSON arena preserving [`ValueRef::Json`] semantics.
    Json {
        /// Contiguous UTF-8 JSON bytes for all rows in the chunk.
        data: String,
        /// `len + 1` byte offsets into `data`.
        offsets: Vec<usize>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Packed binary byte arena.
    Bytes {
        /// Contiguous bytes for all rows in the chunk.
        data: Vec<u8>,
        /// `len + 1` byte offsets into `data`.
        offsets: Vec<usize>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Decimal column.
    Decimal {
        /// Values.
        values: Vec<Decimal>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Date column.
    Date {
        /// Values.
        values: Vec<Date>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Time column.
    Time {
        /// Values.
        values: Vec<Time>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// `DateTime` column.
    DateTime {
        /// Values.
        values: Vec<DateTime>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// UUID column.
    Uuid {
        /// Values.
        values: Vec<Uuid>,
        /// Optional validity mask.
        nulls: Option<Vec<bool>>,
    },
    /// Heterogeneous / dynamic column (used for dynamically typed columns like SQLite mixed affinity or nested Array/Map).
    Mixed(MixedColumn),
}

#[derive(Debug)]
enum MixedCell {
    Value(Value),
    Json(String),
}

impl MixedCell {
    #[inline]
    fn from_value_ref(value: ValueRef<'_>) -> Self {
        match value {
            ValueRef::Json(raw) => Self::Json(raw.to_string()),
            other => Self::Value(other.to_owned()),
        }
    }

    #[inline]
    fn as_ref(&self) -> ValueRef<'_> {
        match self {
            Self::Value(value) => value.as_ref(),
            Self::Json(raw) => ValueRef::Json(raw.as_str()),
        }
    }

    #[inline]
    const fn is_null(&self) -> bool {
        match self {
            Self::Value(value) => value.is_null(),
            Self::Json(_) => false,
        }
    }
}

/// Dynamic heterogeneous column backing [`ColumnBuffer::Mixed`].
#[derive(Debug, Default)]
pub struct MixedColumn {
    values: Vec<MixedCell>,
}

impl DynamicColumn for MixedColumn {
    fn len(&self) -> usize {
        self.values.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.values
            .get(index)
            .map(MixedCell::as_ref)
            .ok_or_else(|| row_oob(index))
    }
}

#[cold]
#[inline(never)]
fn row_oob(row: usize) -> Error {
    Error::decode(format!("row index {row} out of bounds"))
}

#[cold]
#[inline(never)]
fn col_oob(index: usize) -> Error {
    Error::decode(format!("column index {index} out of bounds"))
}

#[inline]
fn is_mask_null(nulls: Option<&[bool]>, row: usize) -> bool {
    nulls.is_some_and(|mask| !mask.get(row).copied().unwrap_or(false))
}

fn ensure_nulls(nulls: &mut Option<Vec<bool>>, current_len: usize) -> &mut Vec<bool> {
    nulls.get_or_insert_with(|| {
        let mut mask = Vec::with_capacity(current_len + 1);
        mask.resize(current_len, true);
        mask
    })
}

impl ColumnBuffer {
    /// Creates a new [`ColumnBuffer`] pre-sized for `capacity` rows of `data_type`.
    #[must_use]
    pub fn with_type_and_capacity(data_type: DataType, capacity: usize) -> Self {
        match data_type {
            DataType::Null | DataType::Unknown => Self::Null { len: 0, capacity },
            DataType::Bool => Self::Bool {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::I8 => Self::I8 {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::I16 => Self::I16 {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::I32 => Self::I32 {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::I64 => Self::I64 {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::I128 => Self::I128 {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::U8 => Self::U8 {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::U16 => Self::U16 {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::U32 => Self::U32 {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::U64 => Self::U64 {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::U128 => Self::U128 {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::F32 => Self::F32 {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::F64 => Self::F64 {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::Str => {
                let mut offsets = Vec::with_capacity(capacity + 1);
                offsets.push(0);
                Self::Str {
                    data: String::with_capacity(capacity.saturating_mul(16)),
                    offsets,
                    nulls: None,
                }
            }
            DataType::Bytes => {
                let mut offsets = Vec::with_capacity(capacity + 1);
                offsets.push(0);
                Self::Bytes {
                    data: Vec::with_capacity(capacity.saturating_mul(16)),
                    offsets,
                    nulls: None,
                }
            }
            DataType::Decimal => Self::Decimal {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::Date => Self::Date {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::Time => Self::Time {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::DateTime => Self::DateTime {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::Uuid => Self::Uuid {
                values: Vec::with_capacity(capacity),
                nulls: None,
            },
            DataType::Array | DataType::Map => Self::Mixed(MixedColumn {
                values: Vec::with_capacity(capacity),
            }),
        }
    }

    /// Returns the number of rows currently stored in this column buffer.
    #[must_use]
    pub const fn len(&self) -> usize {
        match self {
            Self::Null { len, .. } => *len,
            Self::Bool { values, .. } => values.len(),
            Self::I8 { values, .. } => values.len(),
            Self::I16 { values, .. } => values.len(),
            Self::I32 { values, .. } => values.len(),
            Self::I64 { values, .. } => values.len(),
            Self::I128 { values, .. } => values.len(),
            Self::U8 { values, .. } => values.len(),
            Self::U16 { values, .. } => values.len(),
            Self::U32 { values, .. } => values.len(),
            Self::U64 { values, .. } => values.len(),
            Self::U128 { values, .. } => values.len(),
            Self::F32 { values, .. } => values.len(),
            Self::F64 { values, .. } => values.len(),
            Self::Str { offsets, .. }
            | Self::Json { offsets, .. }
            | Self::Bytes { offsets, .. } => offsets.len().saturating_sub(1),
            Self::Decimal { values, .. } => values.len(),
            Self::Date { values, .. } => values.len(),
            Self::Time { values, .. } => values.len(),
            Self::DateTime { values, .. } => values.len(),
            Self::Uuid { values, .. } => values.len(),
            Self::Mixed(col) => col.values.len(),
        }
    }

    /// Returns `true` if this column buffer has zero rows.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Resets row count to 0 while preserving allocated backing capacity for chunk recycling.
    pub fn clear(&mut self) {
        macro_rules! clear_prim {
            ($values:expr, $nulls:expr) => {{
                $values.clear();
                if let Some(mask) = $nulls {
                    mask.clear();
                }
            }};
        }

        match self {
            Self::Null { len, .. } => *len = 0,
            Self::Bool { values, nulls } => clear_prim!(values, nulls),
            Self::I8 { values, nulls } => clear_prim!(values, nulls),
            Self::I16 { values, nulls } => clear_prim!(values, nulls),
            Self::I32 { values, nulls } => clear_prim!(values, nulls),
            Self::I64 { values, nulls } => clear_prim!(values, nulls),
            Self::I128 { values, nulls } => clear_prim!(values, nulls),
            Self::U8 { values, nulls } => clear_prim!(values, nulls),
            Self::U16 { values, nulls } => clear_prim!(values, nulls),
            Self::U32 { values, nulls } => clear_prim!(values, nulls),
            Self::U64 { values, nulls } => clear_prim!(values, nulls),
            Self::U128 { values, nulls } => clear_prim!(values, nulls),
            Self::F32 { values, nulls } => clear_prim!(values, nulls),
            Self::F64 { values, nulls } => clear_prim!(values, nulls),
            Self::Str {
                data,
                offsets,
                nulls,
            }
            | Self::Json {
                data,
                offsets,
                nulls,
            } => {
                data.clear();
                offsets.clear();
                offsets.push(0);
                if let Some(mask) = nulls {
                    mask.clear();
                }
            }
            Self::Bytes {
                data,
                offsets,
                nulls,
            } => {
                data.clear();
                offsets.clear();
                offsets.push(0);
                if let Some(mask) = nulls {
                    mask.clear();
                }
            }
            Self::Decimal { values, nulls } => clear_prim!(values, nulls),
            Self::Date { values, nulls } => clear_prim!(values, nulls),
            Self::Time { values, nulls } => clear_prim!(values, nulls),
            Self::DateTime { values, nulls } => clear_prim!(values, nulls),
            Self::Uuid { values, nulls } => clear_prim!(values, nulls),
            Self::Mixed(col) => col.values.clear(),
        }
    }

    /// Fast-path append of an `i64` cell without constructing a [`ValueRef`].
    #[inline]
    pub fn push_i64(&mut self, value: i64) {
        if let Self::I64 { values, nulls } = self {
            if let Some(mask) = nulls {
                mask.push(true);
            }
            values.push(value);
            return;
        }
        self.push_value_ref(ValueRef::I64(value));
    }

    /// Fast-path append of an `f64` cell without constructing a [`ValueRef`].
    #[inline]
    pub fn push_f64(&mut self, value: f64) {
        if let Self::F64 { values, nulls } = self {
            if let Some(mask) = nulls {
                mask.push(true);
            }
            values.push(value);
            return;
        }
        self.push_value_ref(ValueRef::F64(value));
    }

    /// Fast-path append of a `bool` cell without constructing a [`ValueRef`].
    #[inline]
    pub fn push_bool(&mut self, value: bool) {
        if let Self::Bool { values, nulls } = self {
            if let Some(mask) = nulls {
                mask.push(true);
            }
            values.push(value);
            return;
        }
        self.push_value_ref(ValueRef::Bool(value));
    }

    /// Fast-path append of a `&str` cell without constructing a [`ValueRef`].
    #[inline]
    pub fn push_str(&mut self, value: &str) {
        if let Self::Str {
            data,
            offsets,
            nulls,
        } = self
        {
            if let Some(mask) = nulls {
                mask.push(true);
            }
            data.push_str(value);
            offsets.push(data.len());
            return;
        }
        self.push_value_ref(ValueRef::Str(value));
    }

    /// Fast-path append of a `&[u8]` cell without constructing a [`ValueRef`].
    #[inline]
    pub fn push_bytes(&mut self, value: &[u8]) {
        if let Self::Bytes {
            data,
            offsets,
            nulls,
        } = self
        {
            if let Some(mask) = nulls {
                mask.push(true);
            }
            data.extend_from_slice(value);
            offsets.push(data.len());
            return;
        }
        self.push_value_ref(ValueRef::Bytes(value));
    }

    /// Appends an owned [`Value`] directly without cloning nested `Array`/`Map` payloads.
    pub fn push_value(&mut self, value: Value) {
        match value {
            Value::Null => self.push_null(),
            Value::Array(_) | Value::Map(_) => match self {
                Self::Mixed(col) => col.values.push(MixedCell::Value(value)),
                Self::Null { len, capacity } => {
                    let existing_nulls = *len;
                    let cap = (*capacity).max(existing_nulls + 1);
                    let mut mixed = Vec::with_capacity(cap);
                    mixed.resize_with(existing_nulls, || MixedCell::Value(Value::Null));
                    mixed.push(MixedCell::Value(value));
                    *self = Self::Mixed(MixedColumn { values: mixed });
                }
                this => {
                    this.promote_to_mixed(MixedCell::Value(value));
                }
            },
            other => self.push_value_ref(other.as_ref()),
        }
    }

    /// Appends a [`ValueRef`] to this column, automatically specializing from `Null` on the first
    /// non-null value or falling back to `Mixed` if a column contains heterogeneous runtime types
    /// (such as SQLite dynamic affinity).
    pub fn push_value_ref(&mut self, value: ValueRef<'_>) {
        // Fast path: push NULL into whatever buffer type we currently have.
        if value.is_null() {
            self.push_null();
            return;
        }

        // Specialize Null buffer on first non-null value using the preserved chunk capacity.
        if let Self::Null { len, capacity } = *self {
            let mut specialized = Self::specialize_for(&value, len, capacity);
            specialized.push_value_ref(value);
            *self = specialized;
            return;
        }

        macro_rules! push_prim {
            ($values:expr, $nulls:expr, $v:expr) => {{
                if let Some(mask) = $nulls {
                    mask.push(true);
                }
                $values.push($v);
                return;
            }};
        }

        match (self, value) {
            (Self::Bool { values, nulls }, ValueRef::Bool(v)) => push_prim!(values, nulls, v),
            (Self::I8 { values, nulls }, ValueRef::I8(v)) => push_prim!(values, nulls, v),
            (Self::I16 { values, nulls }, ValueRef::I16(v)) => push_prim!(values, nulls, v),
            (Self::I32 { values, nulls }, ValueRef::I32(v)) => push_prim!(values, nulls, v),
            (Self::I64 { values, nulls }, ValueRef::I64(v)) => push_prim!(values, nulls, v),
            (Self::I128 { values, nulls }, ValueRef::I128(v)) => push_prim!(values, nulls, v),
            (Self::U8 { values, nulls }, ValueRef::U8(v)) => push_prim!(values, nulls, v),
            (Self::U16 { values, nulls }, ValueRef::U16(v)) => push_prim!(values, nulls, v),
            (Self::U32 { values, nulls }, ValueRef::U32(v)) => push_prim!(values, nulls, v),
            (Self::U64 { values, nulls }, ValueRef::U64(v)) => push_prim!(values, nulls, v),
            (Self::U128 { values, nulls }, ValueRef::U128(v)) => push_prim!(values, nulls, v),
            (Self::F32 { values, nulls }, ValueRef::F32(v)) => push_prim!(values, nulls, v),
            (Self::F64 { values, nulls }, ValueRef::F64(v)) => push_prim!(values, nulls, v),
            (
                Self::Str {
                    data,
                    offsets,
                    nulls,
                },
                ValueRef::Str(v),
            )
            | (
                Self::Json {
                    data,
                    offsets,
                    nulls,
                },
                ValueRef::Json(v),
            ) => {
                if let Some(mask) = nulls {
                    mask.push(true);
                }
                data.push_str(v);
                offsets.push(data.len());
            }
            (
                Self::Bytes {
                    data,
                    offsets,
                    nulls,
                },
                ValueRef::Bytes(v),
            ) => {
                if let Some(mask) = nulls {
                    mask.push(true);
                }
                data.extend_from_slice(v);
                offsets.push(data.len());
            }
            (Self::Decimal { values, nulls }, ValueRef::Decimal(v)) => {
                push_prim!(values, nulls, v)
            }
            (Self::Date { values, nulls }, ValueRef::Date(v)) => push_prim!(values, nulls, v),
            (Self::Time { values, nulls }, ValueRef::Time(v)) => push_prim!(values, nulls, v),
            (Self::DateTime { values, nulls }, ValueRef::DateTime(v)) => {
                push_prim!(values, nulls, v)
            }
            (Self::Uuid { values, nulls }, ValueRef::Uuid(v)) => push_prim!(values, nulls, v),
            (Self::Mixed(col), other) => {
                col.values.push(MixedCell::from_value_ref(other));
            }
            (this, other) => {
                // Heterogeneous type in same column (e.g. SQLite mixed affinity): promote to Mixed.
                this.promote_to_mixed(MixedCell::from_value_ref(other));
            }
        }
    }

    /// Appends a `NULL` entry to this column.
    pub fn push_null(&mut self) {
        macro_rules! push_prim_null {
            ($values:expr, $nulls:expr, $default:expr) => {{
                let len = $values.len();
                ensure_nulls($nulls, len).push(false);
                $values.push($default);
            }};
        }

        match self {
            Self::Null { len, .. } => *len += 1,
            Self::Bool { values, nulls } => push_prim_null!(values, nulls, false),
            Self::I8 { values, nulls } => push_prim_null!(values, nulls, 0),
            Self::I16 { values, nulls } => push_prim_null!(values, nulls, 0),
            Self::I32 { values, nulls } => push_prim_null!(values, nulls, 0),
            Self::I64 { values, nulls } => push_prim_null!(values, nulls, 0),
            Self::I128 { values, nulls } => push_prim_null!(values, nulls, 0),
            Self::U8 { values, nulls } => push_prim_null!(values, nulls, 0),
            Self::U16 { values, nulls } => push_prim_null!(values, nulls, 0),
            Self::U32 { values, nulls } => push_prim_null!(values, nulls, 0),
            Self::U64 { values, nulls } => push_prim_null!(values, nulls, 0),
            Self::U128 { values, nulls } => push_prim_null!(values, nulls, 0),
            Self::F32 { values, nulls } => push_prim_null!(values, nulls, 0.0),
            Self::F64 { values, nulls } => push_prim_null!(values, nulls, 0.0),
            Self::Str {
                data,
                offsets,
                nulls,
            }
            | Self::Json {
                data,
                offsets,
                nulls,
            } => {
                let len = offsets.len().saturating_sub(1);
                ensure_nulls(nulls, len).push(false);
                offsets.push(data.len());
            }
            Self::Bytes {
                data,
                offsets,
                nulls,
            } => {
                let len = offsets.len().saturating_sub(1);
                ensure_nulls(nulls, len).push(false);
                offsets.push(data.len());
            }
            Self::Decimal { values, nulls } => push_prim_null!(values, nulls, Decimal::ZERO),
            Self::Date { values, nulls } => push_prim_null!(values, nulls, Date::MIN),
            Self::Time { values, nulls } => push_prim_null!(values, nulls, Time::MIN),
            Self::DateTime { values, nulls } => push_prim_null!(values, nulls, DateTime::MIN),
            Self::Uuid { values, nulls } => push_prim_null!(values, nulls, Uuid::nil()),
            Self::Mixed(col) => col.values.push(MixedCell::Value(Value::Null)),
        }
    }

    fn specialize_for(sample: &ValueRef<'_>, existing_nulls: usize, capacity: usize) -> Self {
        let target_cap = capacity.max(existing_nulls + 1);
        let mut buf = if matches!(sample, ValueRef::Json(_)) {
            let mut offsets = Vec::with_capacity(target_cap + 1);
            offsets.push(0);
            Self::Json {
                data: String::with_capacity(target_cap.saturating_mul(16)),
                offsets,
                nulls: None,
            }
        } else {
            let dtype = match sample {
                ValueRef::Null => DataType::Null,
                ValueRef::Bool(_) => DataType::Bool,
                ValueRef::Bytes(_) => DataType::Bytes,
                ValueRef::I8(_) => DataType::I8,
                ValueRef::I16(_) => DataType::I16,
                ValueRef::I32(_) => DataType::I32,
                ValueRef::I64(_) => DataType::I64,
                ValueRef::I128(_) => DataType::I128,
                ValueRef::U8(_) => DataType::U8,
                ValueRef::U16(_) => DataType::U16,
                ValueRef::U32(_) => DataType::U32,
                ValueRef::U64(_) => DataType::U64,
                ValueRef::U128(_) => DataType::U128,
                ValueRef::F32(_) => DataType::F32,
                ValueRef::F64(_) => DataType::F64,
                ValueRef::Str(_) | ValueRef::Json(_) => DataType::Str,
                ValueRef::Decimal(_) => DataType::Decimal,
                ValueRef::Date(_) => DataType::Date,
                ValueRef::Time(_) => DataType::Time,
                ValueRef::DateTime(_) => DataType::DateTime,
                ValueRef::Uuid(_) => DataType::Uuid,
                ValueRef::Array(_) => DataType::Array,
                ValueRef::Map(_) | ValueRef::Timestamp(_) => DataType::Map,
            };
            Self::with_type_and_capacity(dtype, target_cap)
        };
        for _ in 0..existing_nulls {
            buf.push_null();
        }
        buf
    }

    fn promote_to_mixed(&mut self, next: MixedCell) {
        let len = self.len();
        let mut mixed = Vec::with_capacity(len + 1);
        for row in 0..len {
            let val = self
                .get_value_ref(row)
                .map_or(MixedCell::Value(Value::Null), MixedCell::from_value_ref);
            mixed.push(val);
        }
        mixed.push(next);
        *self = Self::Mixed(MixedColumn { values: mixed });
    }

    /// Reads cell `row` directly as a [`ValueRef`] without constructing an intermediate
    /// [`ColumnData`].
    ///
    /// # Errors
    /// Returns an error if `row` is out of bounds.
    #[inline]
    pub fn get_value_ref(&self, row: usize) -> Result<ValueRef<'_>> {
        macro_rules! read_prim {
            ($values:expr, $nulls:expr, $variant:ident) => {{
                let val = $values.get(row).copied().ok_or_else(|| row_oob(row))?;
                if is_mask_null($nulls.as_deref(), row) {
                    return Ok(ValueRef::Null);
                }
                Ok(ValueRef::$variant(val))
            }};
        }

        match self {
            Self::Null { len, .. } => {
                if row >= *len {
                    Err(row_oob(row))
                } else {
                    Ok(ValueRef::Null)
                }
            }
            Self::Bool { values, nulls } => read_prim!(values, nulls, Bool),
            Self::I8 { values, nulls } => read_prim!(values, nulls, I8),
            Self::I16 { values, nulls } => read_prim!(values, nulls, I16),
            Self::I32 { values, nulls } => read_prim!(values, nulls, I32),
            Self::I64 { values, nulls } => read_prim!(values, nulls, I64),
            Self::I128 { values, nulls } => read_prim!(values, nulls, I128),
            Self::U8 { values, nulls } => read_prim!(values, nulls, U8),
            Self::U16 { values, nulls } => read_prim!(values, nulls, U16),
            Self::U32 { values, nulls } => read_prim!(values, nulls, U32),
            Self::U64 { values, nulls } => read_prim!(values, nulls, U64),
            Self::U128 { values, nulls } => read_prim!(values, nulls, U128),
            Self::F32 { values, nulls } => read_prim!(values, nulls, F32),
            Self::F64 { values, nulls } => read_prim!(values, nulls, F64),
            Self::Str {
                data,
                offsets,
                nulls,
            } => {
                let start = *offsets.get(row).ok_or_else(|| row_oob(row))?;
                let end = *offsets.get(row + 1).ok_or_else(|| row_oob(row))?;
                if is_mask_null(nulls.as_deref(), row) {
                    return Ok(ValueRef::Null);
                }
                let text = data.get(start..end).ok_or_else(|| row_oob(row))?;
                Ok(ValueRef::Str(text))
            }
            Self::Json {
                data,
                offsets,
                nulls,
            } => {
                let start = *offsets.get(row).ok_or_else(|| row_oob(row))?;
                let end = *offsets.get(row + 1).ok_or_else(|| row_oob(row))?;
                if is_mask_null(nulls.as_deref(), row) {
                    return Ok(ValueRef::Null);
                }
                let text = data.get(start..end).ok_or_else(|| row_oob(row))?;
                Ok(ValueRef::Json(text))
            }
            Self::Bytes {
                data,
                offsets,
                nulls,
            } => {
                let start = *offsets.get(row).ok_or_else(|| row_oob(row))?;
                let end = *offsets.get(row + 1).ok_or_else(|| row_oob(row))?;
                if is_mask_null(nulls.as_deref(), row) {
                    return Ok(ValueRef::Null);
                }
                let bytes = data.get(start..end).ok_or_else(|| row_oob(row))?;
                Ok(ValueRef::Bytes(bytes))
            }
            Self::Decimal { values, nulls } => read_prim!(values, nulls, Decimal),
            Self::Date { values, nulls } => read_prim!(values, nulls, Date),
            Self::Time { values, nulls } => read_prim!(values, nulls, Time),
            Self::DateTime { values, nulls } => read_prim!(values, nulls, DateTime),
            Self::Uuid { values, nulls } => read_prim!(values, nulls, Uuid),
            Self::Mixed(col) => col.get_ref(row),
        }
    }

    /// Direct typed `is_null` check without constructing [`ValueRef`].
    #[inline]
    pub(crate) fn is_null_at(&self, row: usize) -> Result<bool> {
        if row >= self.len() {
            return Err(row_oob(row));
        }
        match self {
            Self::Null { .. } => Ok(true),
            Self::Bool { nulls, .. }
            | Self::I8 { nulls, .. }
            | Self::I16 { nulls, .. }
            | Self::I32 { nulls, .. }
            | Self::I64 { nulls, .. }
            | Self::I128 { nulls, .. }
            | Self::U8 { nulls, .. }
            | Self::U16 { nulls, .. }
            | Self::U32 { nulls, .. }
            | Self::U64 { nulls, .. }
            | Self::U128 { nulls, .. }
            | Self::F32 { nulls, .. }
            | Self::F64 { nulls, .. }
            | Self::Str { nulls, .. }
            | Self::Json { nulls, .. }
            | Self::Bytes { nulls, .. }
            | Self::Decimal { nulls, .. }
            | Self::Date { nulls, .. }
            | Self::Time { nulls, .. }
            | Self::DateTime { nulls, .. }
            | Self::Uuid { nulls, .. } => Ok(is_mask_null(nulls.as_deref(), row)),
            Self::Mixed(col) => Ok(col.values.get(row).is_none_or(MixedCell::is_null)),
        }
    }

    /// Direct typed `bool` read bypassing [`ValueRef`] and [`ColumnData`].
    #[inline]
    pub(crate) fn get_bool_at(&self, row: usize) -> Result<Option<bool>> {
        if let Self::Bool { values, nulls } = self {
            let val = *values.get(row).ok_or_else(|| row_oob(row))?;
            if is_mask_null(nulls.as_deref(), row) {
                return Ok(None);
            }
            return Ok(Some(val));
        }
        match self.get_value_ref(row)? {
            ValueRef::Null => Ok(None),
            v => bool::from_value_ref(v).map(Some),
        }
    }

    /// Direct typed `i32` read bypassing [`ValueRef`] and [`ColumnData`].
    #[inline]
    pub(crate) fn get_i32_at(&self, row: usize) -> Result<Option<i32>> {
        if let Self::I32 { values, nulls } = self {
            let val = *values.get(row).ok_or_else(|| row_oob(row))?;
            if is_mask_null(nulls.as_deref(), row) {
                return Ok(None);
            }
            return Ok(Some(val));
        }
        match self.get_value_ref(row)? {
            ValueRef::Null => Ok(None),
            v => i32::from_value_ref(v).map(Some),
        }
    }

    /// Direct typed `i64` read bypassing [`ValueRef`] and [`ColumnData`].
    #[inline]
    pub(crate) fn get_i64_at(&self, row: usize) -> Result<Option<i64>> {
        if let Self::I64 { values, nulls } = self {
            let val = *values.get(row).ok_or_else(|| row_oob(row))?;
            if is_mask_null(nulls.as_deref(), row) {
                return Ok(None);
            }
            return Ok(Some(val));
        }
        match self.get_value_ref(row)? {
            ValueRef::Null => Ok(None),
            v => i64::from_value_ref(v).map(Some),
        }
    }

    /// Direct typed `f32` read bypassing [`ValueRef`] and [`ColumnData`].
    #[inline]
    pub(crate) fn get_f32_at(&self, row: usize) -> Result<Option<f32>> {
        if let Self::F32 { values, nulls } = self {
            let val = *values.get(row).ok_or_else(|| row_oob(row))?;
            if is_mask_null(nulls.as_deref(), row) {
                return Ok(None);
            }
            return Ok(Some(val));
        }
        match self.get_value_ref(row)? {
            ValueRef::Null => Ok(None),
            v => f32::from_value_ref(v).map(Some),
        }
    }

    /// Direct typed `f64` read bypassing [`ValueRef`] and [`ColumnData`].
    #[inline]
    pub(crate) fn get_f64_at(&self, row: usize) -> Result<Option<f64>> {
        if let Self::F64 { values, nulls } = self {
            let val = *values.get(row).ok_or_else(|| row_oob(row))?;
            if is_mask_null(nulls.as_deref(), row) {
                return Ok(None);
            }
            return Ok(Some(val));
        }
        match self.get_value_ref(row)? {
            ValueRef::Null => Ok(None),
            v => f64::from_value_ref(v).map(Some),
        }
    }

    /// Direct zero-copy `&str` read bypassing [`ValueRef`] and [`ColumnData`].
    #[inline]
    pub(crate) fn get_str_at(&self, row: usize) -> Result<Option<&str>> {
        if let Self::Str {
            data,
            offsets,
            nulls,
        }
        | Self::Json {
            data,
            offsets,
            nulls,
        } = self
        {
            let start = *offsets.get(row).ok_or_else(|| row_oob(row))?;
            let end = *offsets.get(row + 1).ok_or_else(|| row_oob(row))?;
            if is_mask_null(nulls.as_deref(), row) {
                return Ok(None);
            }
            return data.get(start..end).map(Some).ok_or_else(|| row_oob(row));
        }
        match self.get_value_ref(row)? {
            ValueRef::Null => Ok(None),
            v => <&str>::from_value_ref(v).map(Some),
        }
    }

    /// Direct zero-copy `&[u8]` read bypassing [`ValueRef`] and [`ColumnData`].
    #[inline]
    pub(crate) fn get_bytes_at(&self, row: usize) -> Result<Option<&[u8]>> {
        if let Self::Bytes {
            data,
            offsets,
            nulls,
        } = self
        {
            let start = *offsets.get(row).ok_or_else(|| row_oob(row))?;
            let end = *offsets.get(row + 1).ok_or_else(|| row_oob(row))?;
            if is_mask_null(nulls.as_deref(), row) {
                return Ok(None);
            }
            return data.get(start..end).map(Some).ok_or_else(|| row_oob(row));
        }
        match self.get_value_ref(row)? {
            ValueRef::Null => Ok(None),
            v => <&[u8]>::from_value_ref(v).map(Some),
        }
    }

    /// Projects this buffer as a zero-copy [`ColumnData`] slice view.
    #[must_use]
    pub fn as_column_data(&self) -> ColumnData<'_> {
        fn to_nulls(nulls: Option<&[bool]>) -> Option<NullBuffer<'_>> {
            nulls.map(NullBuffer::Bools)
        }
        macro_rules! prim_col {
            ($variant:ident, $values:expr, $nulls:expr) => {
                ColumnData::$variant {
                    values: $values,
                    nulls: to_nulls($nulls.as_deref()),
                }
            };
        }
        match self {
            Self::Null { len, .. } => ColumnData::Null { len: *len },
            Self::Bool { values, nulls } => ColumnData::Bool(BoolColumn::Slice {
                values,
                nulls: to_nulls(nulls.as_deref()),
            }),
            Self::I8 { values, nulls } => prim_col!(I8, values, nulls),
            Self::I16 { values, nulls } => prim_col!(I16, values, nulls),
            Self::I32 { values, nulls } => prim_col!(I32, values, nulls),
            Self::I64 { values, nulls } => prim_col!(I64, values, nulls),
            Self::I128 { values, nulls } => prim_col!(I128, values, nulls),
            Self::U8 { values, nulls } => prim_col!(U8, values, nulls),
            Self::U16 { values, nulls } => prim_col!(U16, values, nulls),
            Self::U32 { values, nulls } => prim_col!(U32, values, nulls),
            Self::U64 { values, nulls } => prim_col!(U64, values, nulls),
            Self::U128 { values, nulls } => prim_col!(U128, values, nulls),
            Self::F32 { values, nulls } => prim_col!(F32, values, nulls),
            Self::F64 { values, nulls } => prim_col!(F64, values, nulls),
            Self::Str {
                data,
                offsets,
                nulls,
            } => ColumnData::Str(StrColumn::Packed {
                offsets,
                data: data.as_str(),
                nulls: to_nulls(nulls.as_deref()),
            }),
            Self::Json {
                data,
                offsets,
                nulls,
            } => ColumnData::Json(StrColumn::Packed {
                offsets,
                data: data.as_str(),
                nulls: to_nulls(nulls.as_deref()),
            }),
            Self::Bytes {
                data,
                offsets,
                nulls,
            } => ColumnData::Bytes(BytesColumn::Packed {
                offsets,
                data: data.as_slice(),
                nulls: to_nulls(nulls.as_deref()),
            }),
            Self::Decimal { values, nulls } => prim_col!(Decimal, values, nulls),
            Self::Date { values, nulls } => prim_col!(Date, values, nulls),
            Self::Time { values, nulls } => prim_col!(Time, values, nulls),
            Self::DateTime { values, nulls } => prim_col!(DateTime, values, nulls),
            Self::Uuid { values, nulls } => prim_col!(Uuid, values, nulls),
            Self::Mixed(col) => ColumnData::Dynamic(col),
        }
    }
}

/// Compact, self-contained columnar chunk implementing [`ColumnBatch`] and zero-copy row views.
///
/// Designed for bounded-memory streaming across worker threads (`rusqlite`, `duckdb`, `jdbc`,
/// `clickhouse`, etc.) with 1 allocation per column per chunk instead of per-cell heap allocations.
#[derive(Debug)]
pub struct ColumnChunk {
    schema: Arc<ResultSchema>,
    columns: Vec<ColumnBuffer>,
    num_rows: usize,
}

impl ColumnChunk {
    /// Creates an empty [`ColumnChunk`] pre-sized for `capacity` rows based on `schema`.
    #[must_use]
    pub fn with_capacity(schema: Arc<ResultSchema>, capacity: usize) -> Self {
        let columns = schema
            .columns()
            .iter()
            .map(|col| ColumnBuffer::with_type_and_capacity(col.data_type(), capacity))
            .collect();
        Self {
            schema,
            columns,
            num_rows: 0,
        }
    }

    /// Creates a [`ColumnChunk`] from pre-built [`ColumnBuffer`]s.
    ///
    /// # Errors
    /// Returns an error if column count or row counts do not match `schema`.
    pub fn from_buffers(schema: Arc<ResultSchema>, columns: Vec<ColumnBuffer>) -> Result<Self> {
        if columns.len() != schema.len() {
            return Err(Error::decode(format!(
                "column count mismatch: schema has {}, chunk has {}",
                schema.len(),
                columns.len()
            )));
        }
        let num_rows = columns.first().map_or(0, ColumnBuffer::len);
        for (idx, col) in columns.iter().enumerate() {
            if col.len() != num_rows {
                return Err(Error::decode(format!(
                    "column {idx} has {} rows, expected {num_rows}",
                    col.len()
                )));
            }
        }
        Ok(Self {
            schema,
            columns,
            num_rows,
        })
    }

    /// Resets row count to 0 while retaining all column allocations so the chunk can be recycled.
    pub fn clear(&mut self) {
        for col in &mut self.columns {
            col.clear();
        }
        self.num_rows = 0;
    }

    /// Returns a mutable reference to column buffer `col_index` for building chunks directly.
    #[must_use]
    pub fn column_mut(&mut self, col_index: usize) -> Option<&mut ColumnBuffer> {
        self.columns.get_mut(col_index)
    }

    /// Returns a mutable slice of all column buffers for zero-bounds-check row filling.
    #[must_use]
    pub fn columns_mut(&mut self) -> &mut [ColumnBuffer] {
        &mut self.columns
    }

    /// Marks one completed row after pushing a cell into every column buffer.
    #[inline]
    pub const fn finish_row(&mut self) {
        self.num_rows += 1;
    }

    /// Appends a single cell into column `col_index`.
    #[inline]
    pub fn push_cell(&mut self, col_index: usize, value: ValueRef<'_>) {
        if let Some(col) = self.columns.get_mut(col_index) {
            col.push_value_ref(value);
        }
    }

    /// Appends an owned [`Value`] cell into column `col_index` without cloning nested payloads.
    #[inline]
    pub fn push_owned_cell(&mut self, col_index: usize, value: Value) {
        if let Some(col) = self.columns.get_mut(col_index) {
            col.push_value(value);
        }
    }

    /// Returns the number of rows in this chunk.
    #[must_use]
    pub const fn row_count(&self) -> usize {
        self.num_rows
    }

    /// Returns a zero-copy [`ChunkRowView`] pointing to row `row_index`.
    #[must_use]
    pub const fn row_view(&self, row_index: usize) -> Option<ChunkRowView<'_>> {
        if row_index < self.num_rows {
            Some(ChunkRowView {
                chunk: self,
                row_index,
            })
        } else {
            None
        }
    }
}

impl ColumnBatch for ColumnChunk {
    fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }

    fn num_rows(&self) -> usize {
        self.num_rows
    }

    fn column(&self, index: usize) -> Result<ColumnData<'_>> {
        self.columns
            .get(index)
            .map(ColumnBuffer::as_column_data)
            .ok_or_else(|| col_oob(index))
    }
}

/// Zero-copy [`Row`] view pointing to a single row inside a [`ColumnChunk`].
#[derive(Clone, Copy, Debug)]
pub struct ChunkRowView<'a> {
    chunk: &'a ColumnChunk,
    row_index: usize,
}

impl Row for ChunkRowView<'_> {
    fn schema(&self) -> &ResultSchema {
        &self.chunk.schema
    }

    fn len(&self) -> usize {
        self.chunk.columns.len()
    }

    #[inline]
    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_value_ref(self.row_index)
    }

    #[inline]
    fn is_null(&self, index: usize) -> Result<bool> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .is_null_at(self.row_index)
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_bool_at(self.row_index)
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_i32_at(self.row_index)
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_i64_at(self.row_index)
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_f32_at(self.row_index)
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_f64_at(self.row_index)
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_str_at(self.row_index)
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_bytes_at(self.row_index)
    }
}

/// Cursor holding an owned [`ColumnChunk`] and a row index, implementing [`Row`] directly
/// so streaming [`QueryResult`](crate::QueryResult) cursors can return `Option<&ChunkCursor>` (and
/// `Option<&dyn Row>`) with zero allocation per row.
#[derive(Debug)]
pub struct ChunkCursor {
    chunk: ColumnChunk,
    row_index: usize,
}

impl ChunkCursor {
    /// Creates a new [`ChunkCursor`] positioned at row `0`.
    #[must_use]
    pub const fn new(chunk: ColumnChunk) -> Self {
        Self {
            chunk,
            row_index: 0,
        }
    }

    /// Returns a reference to the underlying [`ColumnChunk`].
    #[must_use]
    pub const fn chunk(&self) -> &ColumnChunk {
        &self.chunk
    }

    /// Consumes this cursor and returns the underlying [`ColumnChunk`] (for chunk recycling).
    #[must_use]
    pub fn into_chunk(self) -> ColumnChunk {
        self.chunk
    }

    /// Sets the active row index.
    #[inline]
    pub const fn set_row(&mut self, row_index: usize) {
        self.row_index = row_index;
    }

    /// Returns the active row index.
    #[must_use]
    #[inline]
    pub const fn row_index(&self) -> usize {
        self.row_index
    }
}

impl Row for ChunkCursor {
    fn schema(&self) -> &ResultSchema {
        &self.chunk.schema
    }

    fn len(&self) -> usize {
        self.chunk.columns.len()
    }

    #[inline]
    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_value_ref(self.row_index)
    }

    #[inline]
    fn is_null(&self, index: usize) -> Result<bool> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .is_null_at(self.row_index)
    }

    #[inline]
    fn get_bool(&self, index: usize) -> Result<Option<bool>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_bool_at(self.row_index)
    }

    #[inline]
    fn get_i32(&self, index: usize) -> Result<Option<i32>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_i32_at(self.row_index)
    }

    #[inline]
    fn get_i64(&self, index: usize) -> Result<Option<i64>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_i64_at(self.row_index)
    }

    #[inline]
    fn get_f32(&self, index: usize) -> Result<Option<f32>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_f32_at(self.row_index)
    }

    #[inline]
    fn get_f64(&self, index: usize) -> Result<Option<f64>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_f64_at(self.row_index)
    }

    #[inline]
    fn get_str(&self, index: usize) -> Result<Option<&str>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_str_at(self.row_index)
    }

    #[inline]
    fn get_bytes(&self, index: usize) -> Result<Option<&[u8]>> {
        self.chunk
            .columns
            .get(index)
            .ok_or_else(|| col_oob(index))?
            .get_bytes_at(self.row_index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorKind;
    use crate::row::RowExt;
    use crate::schema::ColumnInfo;

    #[test]
    fn test_column_chunk_packed_zero_copy() -> Result<()> {
        let schema = ResultSchema::new(vec![
            ColumnInfo::with_type("id", DataType::I64, "BIGINT", Some(false)),
            ColumnInfo::with_type("name", DataType::Str, "TEXT", Some(true)),
            ColumnInfo::with_type("mixed", DataType::Unknown, "", None),
        ]);
        let mut chunk = ColumnChunk::with_capacity(Arc::clone(&schema), 4);

        chunk.push_cell(0, ValueRef::I64(1));
        chunk.push_cell(1, ValueRef::Str("Alice"));
        chunk.push_cell(2, ValueRef::Null);
        chunk.finish_row();

        chunk.push_cell(0, ValueRef::I64(2));
        chunk.push_cell(1, ValueRef::Null);
        chunk.push_cell(2, ValueRef::I64(99));
        chunk.finish_row();

        chunk.push_cell(0, ValueRef::I64(3));
        chunk.push_cell(1, ValueRef::Str("Bob"));
        chunk.push_cell(2, ValueRef::Str("mixed-text"));
        chunk.finish_row();

        assert_eq!(chunk.num_rows(), 3);
        let row0 = chunk.row_view(0).expect("row 0");
        assert_eq!(row0.get::<i64>(0)?, 1);
        assert_eq!(row0.get::<&str>(1)?, "Alice");
        assert_eq!(row0.get::<Option<i64>>(2)?, None);
        assert!(row0.is_null(2)?);
        assert!(!row0.is_null(0)?);

        let row1 = chunk.row_view(1).expect("row 1");
        assert_eq!(row1.get::<Option<&str>>(1)?, None);
        assert_eq!(row1.get::<i64>(2)?, 99);

        let row2 = chunk.row_view(2).expect("row 2");
        assert_eq!(row2.get::<&str>(1)?, "Bob");
        assert_eq!(row2.get::<&str>(2)?, "mixed-text");

        // ColumnBatch slice access
        assert!(matches!(
            chunk.column(0)?,
            ColumnData::I64 {
                values: [1, 2, 3],
                nulls: None
            }
        ));

        // Clear and reuse chunk
        chunk.clear();
        assert_eq!(chunk.num_rows(), 0);
        chunk.push_cell(0, ValueRef::I64(10));
        chunk.push_cell(1, ValueRef::Str("reused"));
        chunk.push_cell(2, ValueRef::Null);
        chunk.finish_row();
        assert_eq!(chunk.num_rows(), 1);
        assert_eq!(chunk.row_view(0).expect("row 0").get::<&str>(1)?, "reused");

        Ok(())
    }

    #[test]
    fn test_column_buffer_all_data_types_and_nulls() -> Result<()> {
        let dec = Decimal::new(425, 2);
        let date = Date::constant(2025, 4, 5);
        let time = Time::constant(6, 7, 8, 0);
        let dt = DateTime::constant(2025, 4, 5, 6, 7, 8, 0);
        let uuid = Uuid::nil();
        let arr_vals = [Value::I32(1)];
        let mut map_vals = indexmap::IndexMap::new();
        map_vals.insert(Value::String("k".to_string()), Value::I32(2));

        let cases: Vec<(DataType, ValueRef<'_>)> = vec![
            (DataType::Bool, ValueRef::Bool(true)),
            (DataType::I8, ValueRef::I8(-1)),
            (DataType::I16, ValueRef::I16(-2)),
            (DataType::I32, ValueRef::I32(-3)),
            (DataType::I64, ValueRef::I64(-4)),
            (DataType::I128, ValueRef::I128(-5)),
            (DataType::U8, ValueRef::U8(1)),
            (DataType::U16, ValueRef::U16(2)),
            (DataType::U32, ValueRef::U32(3)),
            (DataType::U64, ValueRef::U64(4)),
            (DataType::U128, ValueRef::U128(5)),
            (DataType::F32, ValueRef::F32(1.25)),
            (DataType::F64, ValueRef::F64(2.5)),
            (DataType::Str, ValueRef::Str("hello")),
            (DataType::Bytes, ValueRef::Bytes(b"bin")),
            (DataType::Decimal, ValueRef::Decimal(dec)),
            (DataType::Date, ValueRef::Date(date)),
            (DataType::Time, ValueRef::Time(time)),
            (DataType::DateTime, ValueRef::DateTime(dt)),
            (DataType::Uuid, ValueRef::Uuid(uuid)),
            (DataType::Array, ValueRef::Array(&arr_vals)),
            (DataType::Map, ValueRef::Map(&map_vals)),
        ];

        for (dtype, sample) in cases {
            let mut buf = ColumnBuffer::with_type_and_capacity(dtype, 4);
            assert!(buf.is_empty());
            buf.push_value_ref(sample);
            buf.push_null();
            buf.push_value_ref(sample);
            assert_eq!(buf.len(), 3);
            assert!(!buf.is_empty());

            assert_eq!(buf.get_value_ref(0)?, sample);
            assert_eq!(buf.get_value_ref(1)?, ValueRef::Null);
            assert_eq!(buf.get_value_ref(2)?, sample);

            let view = buf.as_column_data();
            assert_eq!(view.get_value_ref(0)?, sample);
            assert_eq!(view.get_value_ref(1)?, ValueRef::Null);
            assert_eq!(view.get_value_ref(2)?, sample);

            buf.clear();
            assert!(buf.is_empty());

            // Null buffer specializing on first non-null after existing nulls
            let mut null_buf = ColumnBuffer::with_type_and_capacity(DataType::Null, 2);
            null_buf.push_value_ref(ValueRef::Null);
            null_buf.push_value_ref(sample);
            assert_eq!(null_buf.len(), 2);
            assert_eq!(null_buf.get_value_ref(0)?, ValueRef::Null);
            assert_eq!(null_buf.get_value_ref(1)?, sample);
        }

        // All-null buffer stays Null
        let mut pure_null = ColumnBuffer::with_type_and_capacity(DataType::Null, 2);
        pure_null.push_null();
        assert_eq!(pure_null.len(), 1);
        assert_eq!(pure_null.get_value_ref(0)?, ValueRef::Null);

        let spec_null = ColumnBuffer::specialize_for(&ValueRef::Null, 2, 4);
        assert_eq!(spec_null.len(), 2);

        Ok(())
    }

    #[test]
    fn test_column_buffer_inference_after_nulls() -> Result<()> {
        let mut buffer = ColumnBuffer::with_type_and_capacity(DataType::Unknown, 2);
        buffer.push_null();
        buffer.clear();
        assert!(buffer.is_empty());
        buffer.push_null();
        buffer.push_f64(1.5);
        assert_eq!(buffer.get_value_ref(0)?, ValueRef::Null);
        assert_eq!(buffer.get_f64_at(1)?, Some(1.5));

        let mut bytes = ColumnBuffer::with_type_and_capacity(DataType::Unknown, 2);
        bytes.push_null();
        bytes.push_bytes(b"ab");
        assert_eq!(bytes.get_bytes_at(0)?, None);
        assert_eq!(bytes.get_bytes_at(1)?, Some(&b"ab"[..]));

        let mut text = ColumnBuffer::with_type_and_capacity(DataType::Str, 2);
        text.push_null();
        text.push_str("hello");
        assert_eq!(text.get_str_at(0)?, None);
        assert_eq!(text.get_str_at(1)?, Some("hello"));

        let mut json = ColumnBuffer::with_type_and_capacity(DataType::Unknown, 2);
        json.push_value_ref(ValueRef::Json("{}"));
        json.push_null();
        assert_eq!(json.get_value_ref(1)?, ValueRef::Null);
        Ok(())
    }

    #[test]
    fn test_column_buffer_typed_push_helpers() -> Result<()> {
        let mut typed_buf = ColumnBuffer::with_type_and_capacity(DataType::Unknown, 4);
        typed_buf.push_i64(7);
        typed_buf.push_i64(8);
        assert_eq!(typed_buf.get_i64_at(0)?, Some(7));
        assert_eq!(typed_buf.get_i64_at(1)?, Some(8));

        let mut str_buf = ColumnBuffer::with_type_and_capacity(DataType::Str, 4);
        str_buf.push_str("hi");
        assert_eq!(str_buf.get_str_at(0)?, Some("hi"));

        let mut bytes_buf = ColumnBuffer::with_type_and_capacity(DataType::Bytes, 4);
        bytes_buf.push_bytes(b"ab");
        assert_eq!(bytes_buf.get_bytes_at(0)?, Some(&b"ab"[..]));

        let mut f64_buf = ColumnBuffer::with_type_and_capacity(DataType::F64, 4);
        f64_buf.push_f64(1.5);
        assert_eq!(f64_buf.get_f64_at(0)?, Some(1.5));

        let mut bool_buf = ColumnBuffer::with_type_and_capacity(DataType::Bool, 4);
        bool_buf.push_bool(true);
        assert_eq!(bool_buf.get_bool_at(0)?, Some(true));

        let mut arr_buf = ColumnBuffer::with_type_and_capacity(DataType::Unknown, 2);
        arr_buf.push_null();
        arr_buf.push_value(Value::Array(vec![Value::I32(1)]));
        assert_eq!(arr_buf.get_value_ref(0)?, ValueRef::Null);
        assert_eq!(arr_buf.get_value_ref(1)?, ValueRef::Array(&[Value::I32(1)]));
        Ok(())
    }

    #[test]
    fn test_column_buffer_push_with_null_mask_and_promote() -> Result<()> {
        let mut i64_nulls = ColumnBuffer::with_type_and_capacity(DataType::I64, 4);
        i64_nulls.push_null();
        i64_nulls.push_i64(42);
        assert_eq!(i64_nulls.get_i64_at(0)?, None);
        assert_eq!(i64_nulls.get_i64_at(1)?, Some(42));
        assert!(i64_nulls.get_value_ref(99).is_err());

        let mut f64_nulls = ColumnBuffer::with_type_and_capacity(DataType::F64, 4);
        f64_nulls.push_null();
        f64_nulls.push_f64(2.5);
        assert_eq!(f64_nulls.get_f64_at(0)?, None);
        assert_eq!(
            f64_nulls.get_f64_at(1)?.map(f64::to_bits),
            Some(2.5f64.to_bits())
        );

        let mut bool_nulls = ColumnBuffer::with_type_and_capacity(DataType::Bool, 4);
        bool_nulls.push_null();
        bool_nulls.push_bool(true);
        assert_eq!(bool_nulls.get_bool_at(0)?, None);
        assert_eq!(bool_nulls.get_bool_at(1)?, Some(true));

        let mut bool_fallback = ColumnBuffer::with_type_and_capacity(DataType::Unknown, 2);
        bool_fallback.push_bool(false);
        assert_eq!(bool_fallback.get_bool_at(0)?, Some(false));

        let mut bytes_nulls = ColumnBuffer::with_type_and_capacity(DataType::Bytes, 4);
        bytes_nulls.push_null();
        bytes_nulls.push_bytes(b"xy");
        assert_eq!(bytes_nulls.get_bytes_at(0)?, None);
        assert_eq!(bytes_nulls.get_bytes_at(1)?, Some(&b"xy"[..]));

        let mut mixed_promote = ColumnBuffer::with_type_and_capacity(DataType::I32, 4);
        mixed_promote.push_value(Value::I32(1));
        mixed_promote.push_value(Value::Null);
        mixed_promote.push_value(Value::Array(vec![Value::I32(2)]));
        assert_eq!(mixed_promote.get_i32_at(0)?, Some(1));
        assert_eq!(mixed_promote.get_i32_at(1)?, None);
        assert_eq!(
            mixed_promote.get_value_ref(2)?,
            ValueRef::Array(&[Value::I32(2)])
        );
        Ok(())
    }

    #[test]
    fn test_column_buffer_typed_getter_fallbacks() -> Result<()> {
        let mut null_col = ColumnBuffer::with_type_and_capacity(DataType::Null, 2);
        null_col.push_null();
        assert!(null_col.is_null_at(0)?);
        assert!(null_col.is_null_at(99).is_err());
        assert!(null_col.get_value_ref(99).is_err());
        assert_eq!(null_col.get_bool_at(0)?, None);
        assert_eq!(null_col.get_i32_at(0)?, None);
        assert_eq!(null_col.get_i64_at(0)?, None);
        assert_eq!(null_col.get_f32_at(0)?, None);
        assert_eq!(null_col.get_f64_at(0)?, None);
        assert_eq!(null_col.get_str_at(0)?, None);
        assert_eq!(null_col.get_bytes_at(0)?, None);

        let mut i32_col = ColumnBuffer::with_type_and_capacity(DataType::I32, 2);
        i32_col.push_null();
        i32_col.push_value_ref(ValueRef::I32(5));
        assert_eq!(i32_col.get_i32_at(0)?, None);
        assert_eq!(i32_col.get_i32_at(1)?, Some(5));

        let mut f32_col = ColumnBuffer::with_type_and_capacity(DataType::F32, 2);
        f32_col.push_null();
        f32_col.push_value_ref(ValueRef::F32(1.5));
        assert_eq!(f32_col.get_f32_at(0)?, None);
        assert_eq!(
            f32_col.get_f32_at(1)?.map(f32::to_bits),
            Some(1.5f32.to_bits())
        );

        let mut mixed_vals = ColumnBuffer::with_type_and_capacity(DataType::Array, 8);
        mixed_vals.push_value_ref(ValueRef::Bool(true));
        mixed_vals.push_value_ref(ValueRef::I32(7));
        mixed_vals.push_value_ref(ValueRef::I64(9));
        mixed_vals.push_value_ref(ValueRef::F32(1.25));
        mixed_vals.push_value_ref(ValueRef::F64(3.5));
        mixed_vals.push_value_ref(ValueRef::Str("s"));
        mixed_vals.push_value_ref(ValueRef::Bytes(b"b"));
        assert_eq!(mixed_vals.get_bool_at(0)?, Some(true));
        assert_eq!(mixed_vals.get_i32_at(1)?, Some(7));
        assert_eq!(mixed_vals.get_i64_at(2)?, Some(9));
        assert_eq!(
            mixed_vals.get_f32_at(3)?.map(f32::to_bits),
            Some(1.25f32.to_bits())
        );
        assert_eq!(
            mixed_vals.get_f64_at(4)?.map(f64::to_bits),
            Some(3.5f64.to_bits())
        );
        assert_eq!(mixed_vals.get_str_at(5)?, Some("s"));
        assert_eq!(mixed_vals.get_bytes_at(6)?, Some(&b"b"[..]));
        Ok(())
    }

    #[test]
    fn test_chunk_from_buffers_cursor_mixed_and_errors() -> Result<()> {
        let schema = ResultSchema::from_names(["a", "b"]);

        let err = ColumnChunk::from_buffers(Arc::clone(&schema), vec![])
            .expect_err("expected column count mismatch");
        assert!(matches!(err.kind(), ErrorKind::Decode(_)));

        let mut c0 = ColumnBuffer::with_type_and_capacity(DataType::I64, 2);
        c0.push_value_ref(ValueRef::I64(10));
        c0.push_value_ref(ValueRef::I64(20));
        let mut c1 = ColumnBuffer::with_type_and_capacity(DataType::Str, 1);
        c1.push_value_ref(ValueRef::Str("only_one"));
        let err = ColumnChunk::from_buffers(Arc::clone(&schema), vec![c0, c1])
            .expect_err("expected row count mismatch");
        assert!(matches!(err.kind(), ErrorKind::Decode(_)));

        let mut c0 = ColumnBuffer::with_type_and_capacity(DataType::I64, 2);
        c0.push_value_ref(ValueRef::I64(10));
        let mut c1 = ColumnBuffer::with_type_and_capacity(DataType::Str, 2);
        c1.push_value_ref(ValueRef::Str("x"));
        let mut chunk = ColumnChunk::from_buffers(Arc::clone(&schema), vec![c0, c1])?;
        assert_eq!(chunk.row_count(), 1);
        assert!(!chunk.is_empty());
        assert_eq!(chunk.schema().len(), 2);
        assert!(chunk.column_mut(0).is_some());
        assert!(chunk.column_mut(99).is_none());
        chunk.push_cell(99, ValueRef::I64(1));
        assert!(chunk.column(99).is_err());

        assert!(chunk.row_view(5).is_none());
        let row_view = chunk.row_view(0).expect("row 0");
        assert_eq!(row_view.schema().len(), 2);
        assert_eq!(row_view.len(), 2);
        assert!(row_view.get_ref(99).is_err());

        verify_chunk_cursor(chunk)?;

        let mixed = MixedColumn::default();
        assert_eq!(mixed.len(), 0);
        assert!(mixed.get_ref(0).is_err());

        Ok(())
    }

    fn verify_chunk_cursor(chunk: ColumnChunk) -> Result<()> {
        let mut cursor = ChunkCursor::new(chunk);
        assert_eq!(cursor.row_index(), 0);
        assert_eq!(cursor.schema().len(), 2);
        assert_eq!(cursor.len(), 2);
        assert_eq!(cursor.get_ref(0)?, ValueRef::I64(10));
        assert_eq!(cursor.get::<i64>(0)?, 10);
        assert_eq!(cursor.get::<&str>(1)?, "x");
        assert!(cursor.get_ref(99).is_err());
        cursor.set_row(0);
        assert_eq!(cursor.chunk().row_count(), 1);
        let reclaimed = cursor.into_chunk();
        assert_eq!(reclaimed.row_count(), 1);
        Ok(())
    }

    fn assert_typed_row_getters(row: &impl Row) -> Result<()> {
        assert!(!row.is_null(0)?);
        assert_eq!(row.get_bool(0)?, Some(true));
        assert_eq!(row.get_i32(1)?, Some(32));
        assert_eq!(row.get_i64(2)?, Some(64));
        assert_eq!(row.get_f32(3)?.map(f32::to_bits), Some(1.5f32.to_bits()));
        assert_eq!(row.get_f64(4)?.map(f64::to_bits), Some(2.5f64.to_bits()));
        assert_eq!(row.get_str(5)?, Some("hi"));
        assert_eq!(row.get_bytes(6)?, Some(&b"bin"[..]));
        assert!(row.is_null(99).is_err());
        assert!(row.get_bool(99).is_err());
        assert!(row.get_i32(99).is_err());
        assert!(row.get_i64(99).is_err());
        assert!(row.get_f32(99).is_err());
        assert!(row.get_f64(99).is_err());
        assert!(row.get_str(99).is_err());
        assert!(row.get_bytes(99).is_err());
        Ok(())
    }

    #[test]
    fn test_chunk_row_view_and_cursor_typed_getters() -> Result<()> {
        let schema = ResultSchema::from_names(["b", "i32", "i64", "f32", "f64", "s", "bin"]);
        let mut chunk = ColumnChunk::with_capacity(schema, 2);
        chunk.push_cell(0, ValueRef::Bool(true));
        chunk.push_cell(1, ValueRef::I32(32));
        chunk.push_cell(2, ValueRef::I64(64));
        chunk.push_cell(3, ValueRef::F32(1.5));
        chunk.push_cell(4, ValueRef::F64(2.5));
        chunk.push_cell(5, ValueRef::Str("hi"));
        chunk.push_cell(6, ValueRef::Bytes(b"bin"));
        chunk.finish_row();

        chunk.push_owned_cell(0, Value::Bool(false));
        chunk.push_owned_cell(1, Value::I32(1));
        chunk.push_owned_cell(2, Value::I64(2));
        chunk.push_owned_cell(3, Value::F32(0.5));
        chunk.push_owned_cell(4, Value::F64(1.5));
        chunk.push_owned_cell(5, Value::String("owned".to_string()));
        chunk.push_owned_cell(6, Value::Bytes(vec![9]));
        chunk.push_owned_cell(99, Value::Null);
        chunk.finish_row();

        let view = chunk.row_view(0).expect("row 0");
        assert_typed_row_getters(&view)?;
        let cursor = ChunkCursor::new(chunk);
        assert_typed_row_getters(&cursor)?;
        Ok(())
    }

    #[test]
    fn test_column_chunk_packed_json_round_trip() -> Result<()> {
        let schema = ResultSchema::new(vec![ColumnInfo::with_type(
            "pure_json",
            DataType::Unknown,
            "JSON",
            Some(true),
        )]);
        let mut chunk = ColumnChunk::with_capacity(schema, 5);
        let values = [
            ValueRef::Null,
            ValueRef::Json(r#"{"a":1}"#),
            ValueRef::Json(r#"[1,2,"three"]"#),
            ValueRef::Json(r#""quoted""#),
            ValueRef::Json("null"),
        ];
        for val in values {
            chunk.push_cell(0, val);
            chunk.finish_row();
        }

        let col = chunk.column(0)?;
        assert!(matches!(col, ColumnData::Json(_)));
        for (idx, expected) in values.iter().enumerate() {
            assert_eq!(col.get_value_ref(idx)?, *expected);
            let row = chunk.row_view(idx).expect("row");
            assert_eq!(row.is_null(0)?, expected.is_null());
        }
        assert_eq!(chunk.row_view(4).expect("row 4").get::<&str>(0)?, "null");
        assert!(col.get_value_ref(99).is_err());

        // Clearing and reusing a Json buffer preserves Json semantics
        chunk.clear();
        assert_eq!(chunk.num_rows(), 0);
        chunk.push_cell(0, ValueRef::Json(r#"{"reused":true}"#));
        chunk.finish_row();
        assert_eq!(
            chunk.row_view(0).expect("reused").get_ref(0)?,
            ValueRef::Json(r#"{"reused":true}"#)
        );
        Ok(())
    }

    #[test]
    fn test_column_chunk_json_mixed_order_independence() -> Result<()> {
        let schema = ResultSchema::new(vec![
            ColumnInfo::with_type("str_then_json", DataType::Str, "TEXT", Some(true)),
            ColumnInfo::with_type("json_then_str", DataType::Unknown, "", Some(true)),
            ColumnInfo::with_type("map_col_json", DataType::Map, "JSONB", Some(true)),
        ]);
        let mut chunk = ColumnChunk::with_capacity(schema, 4);

        let obj = r#"{"a":1}"#;
        let jstr = r#""quoted""#;
        let jnull = "null";
        let rows = [
            [
                ValueRef::Str("plain"),
                ValueRef::Json(obj),
                ValueRef::Json(jnull),
            ],
            [
                ValueRef::Json(obj),
                ValueRef::Str("plain"),
                ValueRef::Json(obj),
            ],
            [ValueRef::Json(jnull), ValueRef::Json(jnull), ValueRef::Null],
            [ValueRef::Null, ValueRef::Null, ValueRef::Json(jstr)],
        ];
        for row in rows {
            for (col_idx, cell) in row.iter().enumerate() {
                chunk.push_cell(col_idx, *cell);
            }
            chunk.finish_row();
        }

        for (row_idx, expected_row) in rows.iter().enumerate() {
            let view = chunk.row_view(row_idx).expect("row");
            for (col_idx, expected) in expected_row.iter().enumerate() {
                assert_eq!(view.get_ref(col_idx)?, *expected);
                assert_eq!(view.is_null(col_idx)?, expected.is_null());
            }
        }

        verify_mixed_json_decoding(&chunk)?;
        Ok(())
    }

    #[cfg(feature = "json")]
    fn verify_mixed_json_decoding(chunk: &ColumnChunk) -> Result<()> {
        assert_eq!(
            chunk.row_view(1).expect("r1").get::<serde_json::Value>(0)?,
            serde_json::json!({"a": 1})
        );
        assert_eq!(
            chunk.row_view(0).expect("r0").get::<serde_json::Value>(1)?,
            serde_json::json!({"a": 1})
        );
        assert_eq!(
            chunk
                .row_view(2)
                .expect("r2")
                .get::<Option<serde_json::Value>>(0)?,
            Some(serde_json::Value::Null)
        );
        assert_eq!(
            chunk
                .row_view(3)
                .expect("r3")
                .get::<Option<serde_json::Value>>(0)?,
            None
        );
        assert_eq!(
            chunk
                .row_view(0)
                .expect("r0")
                .get::<Option<serde_json::Value>>(2)?,
            Some(serde_json::Value::Null)
        );
        assert_eq!(
            chunk
                .row_view(2)
                .expect("r2")
                .get::<Option<serde_json::Value>>(2)?,
            None
        );
        Ok(())
    }

    #[cfg(not(feature = "json"))]
    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches json-feature test helper signature"
    )]
    fn verify_mixed_json_decoding(_chunk: &ColumnChunk) -> Result<()> {
        Ok(())
    }
}
