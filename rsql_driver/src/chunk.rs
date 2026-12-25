use crate::columnar::{
    BoolColumn, BytesColumn, ColumnBatch, ColumnData, DynamicColumn, NullBuffer, StrColumn,
};
use crate::error::{Error, Result};
use crate::row::Row;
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
    /// All-null / uninitialized column.
    Null {
        /// Number of rows pushed so far.
        len: usize,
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

/// Dynamic heterogeneous column backing [`ColumnBuffer::Mixed`].
#[derive(Debug, Default)]
pub struct MixedColumn {
    values: Vec<Value>,
}

impl DynamicColumn for MixedColumn {
    fn len(&self) -> usize {
        self.values.len()
    }

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        self.values
            .get(index)
            .map(Value::as_ref)
            .ok_or_else(|| Error::Decode(format!("row index {index} out of bounds")))
    }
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
            DataType::Null | DataType::Unknown => Self::Null { len: 0 },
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
                    data: String::with_capacity(capacity * 16),
                    offsets,
                    nulls: None,
                }
            }
            DataType::Bytes => {
                let mut offsets = Vec::with_capacity(capacity + 1);
                offsets.push(0);
                Self::Bytes {
                    data: Vec::with_capacity(capacity * 16),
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
            Self::Null { len } => *len,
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
            Self::Str { offsets, .. } | Self::Bytes { offsets, .. } => {
                offsets.len().saturating_sub(1)
            }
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

    /// Appends a [`ValueRef`] to this column, automatically specializing from `Null` on the first
    /// non-null value or falling back to `Mixed` if a column contains heterogeneous runtime types
    /// (such as SQLite dynamic affinity).
    pub fn push_value_ref(&mut self, value: ValueRef<'_>) {
        // Fast path: push NULL into whatever buffer type we currently have.
        if value.is_null() {
            self.push_null();
            return;
        }

        // Specialize Null buffer on first non-null value.
        if let Self::Null { len } = *self {
            let mut specialized = Self::specialize_for(&value, len);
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
                col.values.push(other.into_owned());
            }
            (this, other) => {
                // Heterogeneous type in same column (e.g. SQLite mixed affinity): promote to Mixed.
                this.promote_to_mixed();
                if let Self::Mixed(col) = this {
                    col.values.push(other.into_owned());
                }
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
            Self::Null { len } => *len += 1,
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
            Self::Mixed(col) => col.values.push(Value::Null),
        }
    }

    fn specialize_for(sample: &ValueRef<'_>, existing_nulls: usize) -> Self {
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
            ValueRef::Str(_) => DataType::Str,
            ValueRef::Decimal(_) => DataType::Decimal,
            ValueRef::Date(_) => DataType::Date,
            ValueRef::Time(_) => DataType::Time,
            ValueRef::DateTime(_) => DataType::DateTime,
            ValueRef::Uuid(_) => DataType::Uuid,
            ValueRef::Array(_) => DataType::Array,
            ValueRef::Map(_) => DataType::Map,
        };
        let mut buf = Self::with_type_and_capacity(dtype, existing_nulls.max(64));
        for _ in 0..existing_nulls {
            buf.push_null();
        }
        buf
    }

    fn promote_to_mixed(&mut self) {
        let len = self.len();
        let mut mixed = Vec::with_capacity(len + 1);
        let view = self.as_column_data();
        for row in 0..len {
            let val = view
                .get_value_ref(row)
                .map_or(Value::Null, ValueRef::into_owned);
            mixed.push(val);
        }
        *self = Self::Mixed(MixedColumn { values: mixed });
    }

    /// Projects this buffer as a zero-copy [`ColumnData`] slice view.
    #[must_use]
    pub fn as_column_data(&self) -> ColumnData<'_> {
        fn to_nulls(nulls: Option<&[bool]>) -> Option<NullBuffer<'_>> {
            nulls.map(NullBuffer::Bools)
        }
        match self {
            Self::Null { len } => ColumnData::Null { len: *len },
            Self::Bool { values, nulls } => ColumnData::Bool(BoolColumn::Slice {
                values,
                nulls: to_nulls(nulls.as_deref()),
            }),
            Self::I8 { values, nulls } => ColumnData::I8 {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::I16 { values, nulls } => ColumnData::I16 {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::I32 { values, nulls } => ColumnData::I32 {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::I64 { values, nulls } => ColumnData::I64 {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::I128 { values, nulls } => ColumnData::I128 {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::U8 { values, nulls } => ColumnData::U8 {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::U16 { values, nulls } => ColumnData::U16 {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::U32 { values, nulls } => ColumnData::U32 {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::U64 { values, nulls } => ColumnData::U64 {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::U128 { values, nulls } => ColumnData::U128 {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::F32 { values, nulls } => ColumnData::F32 {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::F64 { values, nulls } => ColumnData::F64 {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::Str {
                data,
                offsets,
                nulls,
            } => ColumnData::Str(StrColumn::Packed {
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
            Self::Decimal { values, nulls } => ColumnData::Decimal {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::Date { values, nulls } => ColumnData::Date {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::Time { values, nulls } => ColumnData::Time {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::DateTime { values, nulls } => ColumnData::DateTime {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
            Self::Uuid { values, nulls } => ColumnData::Uuid {
                values,
                nulls: to_nulls(nulls.as_deref()),
            },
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
    /// Returns [`Error::Decode`] if column count or row counts do not match `schema`.
    pub fn from_buffers(schema: Arc<ResultSchema>, columns: Vec<ColumnBuffer>) -> Result<Self> {
        if columns.len() != schema.len() {
            return Err(Error::Decode(format!(
                "column count mismatch: schema has {}, chunk has {}",
                schema.len(),
                columns.len()
            )));
        }
        let num_rows = columns.first().map_or(0, ColumnBuffer::len);
        for (idx, col) in columns.iter().enumerate() {
            if col.len() != num_rows {
                return Err(Error::Decode(format!(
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

    /// Returns a mutable reference to column buffer `col_index` for building chunks directly.
    #[must_use]
    pub fn column_mut(&mut self, col_index: usize) -> Option<&mut ColumnBuffer> {
        self.columns.get_mut(col_index)
    }

    /// Marks one completed row after pushing a cell into every column buffer.
    pub const fn finish_row(&mut self) {
        self.num_rows += 1;
    }

    /// Appends a single cell into column `col_index`.
    pub fn push_cell(&mut self, col_index: usize, value: ValueRef<'_>) {
        if let Some(col) = self.columns.get_mut(col_index) {
            col.push_value_ref(value);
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
            .ok_or_else(|| Error::Decode(format!("column index {index} out of bounds")))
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

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let col = self
            .chunk
            .columns
            .get(index)
            .ok_or_else(|| Error::Decode(format!("column index {index} out of bounds")))?;
        col.as_column_data().get_value_ref(self.row_index)
    }
}

/// Cursor holding an owned [`ColumnChunk`] and a row index, implementing [`Row`] directly
/// so streaming [`QueryResult`](crate::QueryResult) cursors can return `Option<&dyn Row>` with
/// zero allocation per row.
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

    /// Sets the active row index.
    pub const fn set_row(&mut self, row_index: usize) {
        self.row_index = row_index;
    }

    /// Returns the active row index.
    #[must_use]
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

    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
        let col = self
            .chunk
            .columns
            .get(index)
            .ok_or_else(|| Error::Decode(format!("column index {index} out of bounds")))?;
        col.as_column_data().get_value_ref(self.row_index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

        let row1 = chunk.row_view(1).expect("row 1");
        assert_eq!(row1.get::<Option<&str>>(1)?, None);
        assert_eq!(row1.get::<i64>(2)?, 99);

        let row2 = chunk.row_view(2).expect("row 2");
        assert_eq!(row2.get::<&str>(1)?, "Bob");
        assert_eq!(row2.get::<&str>(2)?, "mixed-text");

        // ColumnBatch slice access
        let ColumnData::I64 { values, nulls } = chunk.column(0)? else {
            panic!("expected I64 column");
        };
        assert_eq!(values, &[1, 2, 3]);
        assert!(nulls.is_none());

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
            (
                DataType::Array,
                ValueRef::Array(crate::ArrayRef::Borrowed(&arr_vals)),
            ),
            (
                DataType::Map,
                ValueRef::Map(crate::MapRef::Borrowed(&map_vals)),
            ),
        ];

        for (dtype, sample) in cases {
            // Typed buffer: value -> null -> value (exercises nulls mask allocation and push with existing mask)
            let mut buf = ColumnBuffer::with_type_and_capacity(dtype, 4);
            assert!(buf.is_empty());
            buf.push_value_ref(sample.clone());
            buf.push_null();
            buf.push_value_ref(sample.clone());
            assert_eq!(buf.len(), 3);
            assert!(!buf.is_empty());

            let view = buf.as_column_data();
            assert_eq!(view.get_value_ref(0)?, sample);
            assert_eq!(view.get_value_ref(1)?, ValueRef::Null);
            assert_eq!(view.get_value_ref(2)?, sample);

            // Null buffer specializing on first non-null after existing nulls
            let mut null_buf = ColumnBuffer::with_type_and_capacity(DataType::Null, 2);
            null_buf.push_value_ref(ValueRef::Null);
            null_buf.push_value_ref(sample.clone());
            assert_eq!(null_buf.len(), 2);
            let null_view = null_buf.as_column_data();
            assert_eq!(null_view.get_value_ref(0)?, ValueRef::Null);
            assert_eq!(null_view.get_value_ref(1)?, sample);
        }

        // All-null buffer stays Null
        let mut pure_null = ColumnBuffer::with_type_and_capacity(DataType::Null, 2);
        pure_null.push_null();
        assert_eq!(pure_null.len(), 1);
        assert_eq!(pure_null.as_column_data().get_value_ref(0)?, ValueRef::Null);

        // specialize_for(Null) path directly
        let spec_null = ColumnBuffer::specialize_for(&ValueRef::Null, 2);
        assert_eq!(spec_null.len(), 2);

        Ok(())
    }

    #[test]
    fn test_chunk_from_buffers_cursor_mixed_and_errors() -> Result<()> {
        let schema = ResultSchema::from_names(["a", "b"]);

        // Column count mismatch
        let err = ColumnChunk::from_buffers(Arc::clone(&schema), vec![])
            .expect_err("expected column count mismatch");
        assert!(matches!(err, Error::Decode(_)));

        // Row count mismatch
        let mut c0 = ColumnBuffer::with_type_and_capacity(DataType::I64, 2);
        c0.push_value_ref(ValueRef::I64(10));
        c0.push_value_ref(ValueRef::I64(20));
        let mut c1 = ColumnBuffer::with_type_and_capacity(DataType::Str, 1);
        c1.push_value_ref(ValueRef::Str("only_one"));
        let err = ColumnChunk::from_buffers(Arc::clone(&schema), vec![c0, c1])
            .expect_err("expected row count mismatch");
        assert!(matches!(err, Error::Decode(_)));

        // Valid from_buffers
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
        // Out-of-bounds push_cell is a no-op
        chunk.push_cell(99, ValueRef::I64(1));
        assert!(chunk.column(99).is_err());

        // ChunkRowView bounds and access
        assert!(chunk.row_view(5).is_none());
        let row_view = chunk.row_view(0).expect("row 0");
        assert_eq!(row_view.schema().len(), 2);
        assert_eq!(row_view.len(), 2);
        assert!(row_view.get_ref(99).is_err());

        // ChunkCursor
        let mut cursor = ChunkCursor::new(chunk);
        assert_eq!(cursor.row_index(), 0);
        assert_eq!(cursor.schema().len(), 2);
        assert_eq!(cursor.len(), 2);
        assert_eq!(cursor.get_ref(0)?, ValueRef::I64(10));
        assert!(cursor.get_ref(99).is_err());
        cursor.set_row(0);
        assert_eq!(cursor.chunk().row_count(), 1);

        // MixedColumn out-of-bounds and Default
        let mixed = MixedColumn::default();
        assert_eq!(mixed.len(), 0);
        assert!(mixed.get_ref(0).is_err());

        Ok(())
    }
}
