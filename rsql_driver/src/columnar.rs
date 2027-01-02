use crate::error::{Error, Result};
use crate::row::FromSql;
use crate::schema::ResultSchema;
use crate::value::{Value, ValueRef};
use indexmap::IndexMap;
use jiff::civil::{Date, DateTime, Time};
use rust_decimal::Decimal;
use std::borrow::Cow;
use std::fmt::Debug;
use std::hash::Hash;
use std::marker::PhantomData;
use std::sync::Arc;
use uuid::Uuid;

/// Validity bitmap or boolean mask for nullable columnar buffers.
///
/// Follows the Arrow convention: a set bit (`1`) or `true` means valid (non-null);
/// a cleared bit (`0`) or `false` means `NULL`.
#[derive(Clone, Copy, Debug)]
pub enum NullBuffer<'a> {
    /// LSB-first bit-packed validity bitmap (Arrow-compatible, zero-copy).
    Bitmap {
        /// Backing bitmap bytes.
        bytes: &'a [u8],
        /// Starting bit offset within `bytes`.
        offset: usize,
        /// Number of elements covered.
        len: usize,
    },
    /// Byte-per-element validity mask (`true` = valid, `false` = null).
    Bools(&'a [bool]),
}

impl NullBuffer<'_> {
    /// Returns `true` if the element at `index` is valid (non-null).
    #[must_use]
    pub fn is_valid(&self, index: usize) -> bool {
        match self {
            Self::Bitmap { bytes, offset, len } => {
                if index >= *len {
                    return false;
                }
                let bit = offset + index;
                let byte_idx = bit / 8;
                let bit_idx = bit % 8;
                bytes
                    .get(byte_idx)
                    .is_some_and(|byte| (byte & (1u8 << bit_idx)) != 0)
            }
            Self::Bools(bools) => bools.get(index).copied().unwrap_or(false),
        }
    }

    /// Returns `true` if the element at `index` is `NULL`.
    #[must_use]
    pub fn is_null(&self, index: usize) -> bool {
        !self.is_valid(index)
    }

    /// Truncates this validity buffer to at most `max_len` elements (zero copy).
    #[must_use]
    pub fn truncate(self, max_len: usize) -> Self {
        match self {
            Self::Bitmap { bytes, offset, len } => Self::Bitmap {
                bytes,
                offset,
                len: len.min(max_len),
            },
            Self::Bools(bools) => Self::Bools(bools.get(..max_len).unwrap_or(bools)),
        }
    }
}

/// Zero-copy view of a boolean column (bit-packed or `bool` slice).
#[derive(Clone, Copy, Debug)]
pub enum BoolColumn<'a> {
    /// Contiguous `&[bool]` values with optional null buffer.
    Slice {
        /// Boolean values.
        values: &'a [bool],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Arrow-compatible LSB bit-packed boolean buffer.
    Bitmap {
        /// Bit-packed values (`1` = true, `0` = false).
        bytes: &'a [u8],
        /// Starting bit offset.
        offset: usize,
        /// Number of rows.
        len: usize,
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
}

impl BoolColumn<'_> {
    /// Returns the number of elements in this column.
    #[must_use]
    pub const fn len(&self) -> usize {
        match self {
            Self::Slice { values, .. } => values.len(),
            Self::Bitmap { len, .. } => *len,
        }
    }

    /// Returns `true` if the column has zero rows.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the boolean at `index`, or `None` if `NULL` or out of bounds.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<bool> {
        match self {
            Self::Slice { values, nulls } => {
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return None;
                }
                values.get(index).copied()
            }
            Self::Bitmap {
                bytes,
                offset,
                len,
                nulls,
            } => {
                if index >= *len || nulls.is_some_and(|n| n.is_null(index)) {
                    return None;
                }
                let bit = offset + index;
                bytes
                    .get(bit / 8)
                    .map(|byte| (byte & (1u8 << (bit % 8))) != 0)
            }
        }
    }

    /// Truncates this column view to at most `max_len` rows (zero copy).
    #[must_use]
    pub fn truncate(self, max_len: usize) -> Self {
        match self {
            Self::Slice { values, nulls } => Self::Slice {
                values: values.get(..max_len).unwrap_or(values),
                nulls: nulls.map(|n| n.truncate(max_len)),
            },
            Self::Bitmap {
                bytes,
                offset,
                len,
                nulls,
            } => Self::Bitmap {
                bytes,
                offset,
                len: len.min(max_len),
                nulls: nulls.map(|n| n.truncate(max_len)),
            },
        }
    }
}

/// Dynamic fallback for string columns backed by non-contiguous views (e.g. Polars `Utf8View`).
pub trait DynamicStrColumn: Debug + Send + Sync {
    /// Number of rows in the column.
    fn len(&self) -> usize;

    /// Returns `true` if the column has zero rows.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the borrowed string slice at `index`, or `None` if `NULL`.
    fn get(&self, index: usize) -> Option<&str>;
}

/// Dynamic fallback for binary columns backed by non-contiguous views.
pub trait DynamicBytesColumn: Debug + Send + Sync {
    /// Number of rows in the column.
    fn len(&self) -> usize;

    /// Returns `true` if the column has zero rows.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the borrowed byte slice at `index`, or `None` if `NULL`.
    fn get(&self, index: usize) -> Option<&[u8]>;
}

/// Dynamic fallback for complex or driver-specific columns (nested structs, lists, etc.).
pub trait DynamicColumn: Debug + Send + Sync {
    /// Number of rows in the column.
    fn len(&self) -> usize;

    /// Returns `true` if the column has zero rows.
    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Decodes the value at `index` into a [`ValueRef`].
    ///
    /// # Errors
    /// Returns [`ErrorKind::Decode`](crate::ErrorKind::Decode) if decoding fails or `index` is out of bounds.
    fn get_ref(&self, index: usize) -> Result<ValueRef<'_>>;
}

/// Zero-copy view of a UTF-8 string column.
#[derive(Clone, Copy, Debug)]
pub enum StrColumn<'a> {
    /// Arrow-compatible 32-bit offset string buffer.
    Offsets32 {
        /// `len + 1` byte offsets.
        offsets: &'a [i32],
        /// Contiguous UTF-8 data bytes.
        data: &'a [u8],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Arrow-compatible 64-bit offset string buffer.
    Offsets64 {
        /// `len + 1` byte offsets.
        offsets: &'a [i64],
        /// Contiguous UTF-8 data bytes.
        data: &'a [u8],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Packed `String` arena with `usize` offsets (used by [`ColumnChunk`](crate::ColumnChunk)).
    Packed {
        /// `len + 1` byte offsets.
        offsets: &'a [usize],
        /// Contiguous validated UTF-8 buffer.
        data: &'a str,
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Dynamic string column adapter (e.g. Polars `StringChunked`).
    Dynamic(&'a dyn DynamicStrColumn),
    /// Row-sliced dynamic string column adapter (capped at `len` rows).
    DynamicSlice {
        /// Underlying dynamic string column.
        col: &'a dyn DynamicStrColumn,
        /// Capped row count.
        len: usize,
    },
}

impl<'a> StrColumn<'a> {
    /// Returns the number of rows in this column.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Offsets32 { offsets, .. } => offsets.len().saturating_sub(1),
            Self::Offsets64 { offsets, .. } => offsets.len().saturating_sub(1),
            Self::Packed { offsets, .. } => offsets.len().saturating_sub(1),
            Self::Dynamic(col) => col.len(),
            Self::DynamicSlice { len, .. } => *len,
        }
    }

    /// Returns `true` if this column has zero rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Truncates this string column view to at most `max_len` rows (zero copy).
    #[must_use]
    pub fn truncate(self, max_len: usize) -> Self {
        match self {
            Self::Offsets32 {
                offsets,
                data,
                nulls,
            } => Self::Offsets32 {
                offsets: offsets.get(..=max_len).unwrap_or(offsets),
                data,
                nulls: nulls.map(|n| n.truncate(max_len)),
            },
            Self::Offsets64 {
                offsets,
                data,
                nulls,
            } => Self::Offsets64 {
                offsets: offsets.get(..=max_len).unwrap_or(offsets),
                data,
                nulls: nulls.map(|n| n.truncate(max_len)),
            },
            Self::Packed {
                offsets,
                data,
                nulls,
            } => Self::Packed {
                offsets: offsets.get(..=max_len).unwrap_or(offsets),
                data,
                nulls: nulls.map(|n| n.truncate(max_len)),
            },
            Self::Dynamic(col) => Self::DynamicSlice {
                col,
                len: col.len().min(max_len),
            },
            Self::DynamicSlice { col, len } => Self::DynamicSlice {
                col,
                len: len.min(max_len),
            },
        }
    }

    /// Returns the string at `index`, or `None` if `NULL` or out of bounds.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&'a str> {
        self.try_get(index).ok().flatten()
    }

    /// Returns the string at `index`, returning `Ok(None)` for SQL `NULL` and propagating
    /// out-of-bounds, corrupted-offset, or invalid-UTF-8 errors instead of collapsing them to
    /// `None`.
    ///
    /// # Errors
    /// Returns [`ErrorKind::Decode`](crate::ErrorKind::Decode) if `index` is out of bounds,
    /// offsets are invalid, or the backing bytes are not valid UTF-8.
    pub fn try_get(&self, index: usize) -> Result<Option<&'a str>> {
        match self {
            Self::Offsets32 {
                offsets,
                data,
                nulls,
            } => {
                if index >= offsets.len().saturating_sub(1) {
                    return Err(batch_row_oob(index));
                }
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return Ok(None);
                }
                let raw_start = *offsets.get(index).ok_or_else(|| batch_row_oob(index))?;
                let raw_end = *offsets.get(index + 1).ok_or_else(|| batch_row_oob(index))?;
                let start = usize::try_from(raw_start)
                    .map_err(|err| Error::decode(format!("invalid string offset: {err}")))?;
                let end = usize::try_from(raw_end)
                    .map_err(|err| Error::decode(format!("invalid string offset: {err}")))?;
                let slice = data.get(start..end).ok_or_else(|| {
                    Error::decode(format!(
                        "string offset range {start}..{end} out of bounds for length {}",
                        data.len()
                    ))
                })?;
                Ok(Some(std::str::from_utf8(slice)?))
            }
            Self::Offsets64 {
                offsets,
                data,
                nulls,
            } => {
                if index >= offsets.len().saturating_sub(1) {
                    return Err(batch_row_oob(index));
                }
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return Ok(None);
                }
                let raw_start = *offsets.get(index).ok_or_else(|| batch_row_oob(index))?;
                let raw_end = *offsets.get(index + 1).ok_or_else(|| batch_row_oob(index))?;
                let start = usize::try_from(raw_start)
                    .map_err(|err| Error::decode(format!("invalid string offset: {err}")))?;
                let end = usize::try_from(raw_end)
                    .map_err(|err| Error::decode(format!("invalid string offset: {err}")))?;
                let slice = data.get(start..end).ok_or_else(|| {
                    Error::decode(format!(
                        "string offset range {start}..{end} out of bounds for length {}",
                        data.len()
                    ))
                })?;
                Ok(Some(std::str::from_utf8(slice)?))
            }
            Self::Packed {
                offsets,
                data,
                nulls,
            } => {
                if index >= offsets.len().saturating_sub(1) {
                    return Err(batch_row_oob(index));
                }
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return Ok(None);
                }
                let start = *offsets.get(index).ok_or_else(|| batch_row_oob(index))?;
                let end = *offsets.get(index + 1).ok_or_else(|| batch_row_oob(index))?;
                data.get(start..end).map(Some).ok_or_else(|| {
                    Error::decode(format!(
                        "packed string offset range {start}..{end} out of bounds for length {}",
                        data.len()
                    ))
                })
            }
            Self::Dynamic(col) => {
                if index >= col.len() {
                    return Err(batch_row_oob(index));
                }
                Ok(col.get(index))
            }
            Self::DynamicSlice { col, len } => {
                if index >= *len {
                    return Err(batch_row_oob(index));
                }
                Ok(col.get(index))
            }
        }
    }
}

/// Zero-copy view of a binary byte-slice column.
#[derive(Clone, Copy, Debug)]
pub enum BytesColumn<'a> {
    /// Arrow-compatible 32-bit offset binary buffer.
    Offsets32 {
        /// `len + 1` byte offsets.
        offsets: &'a [i32],
        /// Contiguous byte buffer.
        data: &'a [u8],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Arrow-compatible 64-bit offset binary buffer.
    Offsets64 {
        /// `len + 1` byte offsets.
        offsets: &'a [i64],
        /// Contiguous byte buffer.
        data: &'a [u8],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Packed byte arena with `usize` offsets.
    Packed {
        /// `len + 1` byte offsets.
        offsets: &'a [usize],
        /// Contiguous byte buffer.
        data: &'a [u8],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Dynamic binary column adapter.
    Dynamic(&'a dyn DynamicBytesColumn),
    /// Row-sliced dynamic binary column adapter (capped at `len` rows).
    DynamicSlice {
        /// Underlying dynamic binary column.
        col: &'a dyn DynamicBytesColumn,
        /// Capped row count.
        len: usize,
    },
}

impl<'a> BytesColumn<'a> {
    /// Returns the number of rows in this column.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Offsets32 { offsets, .. } => offsets.len().saturating_sub(1),
            Self::Offsets64 { offsets, .. } => offsets.len().saturating_sub(1),
            Self::Packed { offsets, .. } => offsets.len().saturating_sub(1),
            Self::Dynamic(col) => col.len(),
            Self::DynamicSlice { len, .. } => *len,
        }
    }

    /// Returns `true` if this column has zero rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Truncates this binary column view to at most `max_len` rows (zero copy).
    #[must_use]
    pub fn truncate(self, max_len: usize) -> Self {
        match self {
            Self::Offsets32 {
                offsets,
                data,
                nulls,
            } => Self::Offsets32 {
                offsets: offsets.get(..=max_len).unwrap_or(offsets),
                data,
                nulls: nulls.map(|n| n.truncate(max_len)),
            },
            Self::Offsets64 {
                offsets,
                data,
                nulls,
            } => Self::Offsets64 {
                offsets: offsets.get(..=max_len).unwrap_or(offsets),
                data,
                nulls: nulls.map(|n| n.truncate(max_len)),
            },
            Self::Packed {
                offsets,
                data,
                nulls,
            } => Self::Packed {
                offsets: offsets.get(..=max_len).unwrap_or(offsets),
                data,
                nulls: nulls.map(|n| n.truncate(max_len)),
            },
            Self::Dynamic(col) => Self::DynamicSlice {
                col,
                len: col.len().min(max_len),
            },
            Self::DynamicSlice { col, len } => Self::DynamicSlice {
                col,
                len: len.min(max_len),
            },
        }
    }

    /// Returns the byte slice at `index`, or `None` if `NULL` or out of bounds.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&'a [u8]> {
        self.try_get(index).ok().flatten()
    }

    /// Returns the byte slice at `index`, returning `Ok(None)` for SQL `NULL` and propagating
    /// out-of-bounds or corrupted-offset errors instead of collapsing them to `None`.
    ///
    /// # Errors
    /// Returns [`ErrorKind::Decode`](crate::ErrorKind::Decode) if `index` is out of bounds or
    /// offsets are invalid.
    pub fn try_get(&self, index: usize) -> Result<Option<&'a [u8]>> {
        match self {
            Self::Offsets32 {
                offsets,
                data,
                nulls,
            } => {
                if index >= offsets.len().saturating_sub(1) {
                    return Err(batch_row_oob(index));
                }
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return Ok(None);
                }
                let raw_start = *offsets.get(index).ok_or_else(|| batch_row_oob(index))?;
                let raw_end = *offsets.get(index + 1).ok_or_else(|| batch_row_oob(index))?;
                let start = usize::try_from(raw_start)
                    .map_err(|err| Error::decode(format!("invalid binary offset: {err}")))?;
                let end = usize::try_from(raw_end)
                    .map_err(|err| Error::decode(format!("invalid binary offset: {err}")))?;
                data.get(start..end).map(Some).ok_or_else(|| {
                    Error::decode(format!(
                        "binary offset range {start}..{end} out of bounds for length {}",
                        data.len()
                    ))
                })
            }
            Self::Offsets64 {
                offsets,
                data,
                nulls,
            } => {
                if index >= offsets.len().saturating_sub(1) {
                    return Err(batch_row_oob(index));
                }
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return Ok(None);
                }
                let raw_start = *offsets.get(index).ok_or_else(|| batch_row_oob(index))?;
                let raw_end = *offsets.get(index + 1).ok_or_else(|| batch_row_oob(index))?;
                let start = usize::try_from(raw_start)
                    .map_err(|err| Error::decode(format!("invalid binary offset: {err}")))?;
                let end = usize::try_from(raw_end)
                    .map_err(|err| Error::decode(format!("invalid binary offset: {err}")))?;
                data.get(start..end).map(Some).ok_or_else(|| {
                    Error::decode(format!(
                        "binary offset range {start}..{end} out of bounds for length {}",
                        data.len()
                    ))
                })
            }
            Self::Packed {
                offsets,
                data,
                nulls,
            } => {
                if index >= offsets.len().saturating_sub(1) {
                    return Err(batch_row_oob(index));
                }
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return Ok(None);
                }
                let start = *offsets.get(index).ok_or_else(|| batch_row_oob(index))?;
                let end = *offsets.get(index + 1).ok_or_else(|| batch_row_oob(index))?;
                data.get(start..end).map(Some).ok_or_else(|| {
                    Error::decode(format!(
                        "packed binary offset range {start}..{end} out of bounds for length {}",
                        data.len()
                    ))
                })
            }
            Self::Dynamic(col) => {
                if index >= col.len() {
                    return Err(batch_row_oob(index));
                }
                Ok(col.get(index))
            }
            Self::DynamicSlice { col, len } => {
                if index >= *len {
                    return Err(batch_row_oob(index));
                }
                Ok(col.get(index))
            }
        }
    }
}

/// Arrow-free, zero-copy typed column view exposed by [`ColumnBatch`].
#[derive(Clone, Copy, Debug)]
pub enum ColumnData<'a> {
    /// All-null column of `len` rows.
    Null {
        /// Number of null rows.
        len: usize,
    },
    /// Boolean column.
    Bool(BoolColumn<'a>),
    /// Signed 8-bit integer column.
    I8 {
        /// Contiguous values.
        values: &'a [i8],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Signed 16-bit integer column.
    I16 {
        /// Contiguous values.
        values: &'a [i16],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Signed 32-bit integer column.
    I32 {
        /// Contiguous values.
        values: &'a [i32],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Signed 64-bit integer column.
    I64 {
        /// Contiguous values.
        values: &'a [i64],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Signed 128-bit integer column.
    I128 {
        /// Contiguous values.
        values: &'a [i128],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Unsigned 8-bit integer column.
    U8 {
        /// Contiguous values.
        values: &'a [u8],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Unsigned 16-bit integer column.
    U16 {
        /// Contiguous values.
        values: &'a [u16],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Unsigned 32-bit integer column.
    U32 {
        /// Contiguous values.
        values: &'a [u32],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Unsigned 64-bit integer column.
    U64 {
        /// Contiguous values.
        values: &'a [u64],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Unsigned 128-bit integer column.
    U128 {
        /// Contiguous values.
        values: &'a [u128],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// 32-bit floating-point column.
    F32 {
        /// Contiguous values.
        values: &'a [f32],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// 64-bit floating-point column.
    F64 {
        /// Contiguous values.
        values: &'a [f64],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// UTF-8 string column.
    Str(StrColumn<'a>),
    /// Raw UTF-8 JSON column preserving [`ValueRef::Json`] semantics.
    Json(StrColumn<'a>),
    /// Binary bytes column.
    Bytes(BytesColumn<'a>),
    /// Fixed-point decimal column.
    Decimal {
        /// Contiguous values.
        values: &'a [Decimal],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Calendar date column.
    Date {
        /// Contiguous values.
        values: &'a [Date],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Wall-clock time column.
    Time {
        /// Contiguous values.
        values: &'a [Time],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Civil date and time column.
    DateTime {
        /// Contiguous values.
        values: &'a [DateTime],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// UUID column.
    Uuid {
        /// Contiguous values.
        values: &'a [Uuid],
        /// Optional validity buffer.
        nulls: Option<NullBuffer<'a>>,
    },
    /// Dynamic fallback for nested or driver-specific column types.
    Dynamic(&'a dyn DynamicColumn),
    /// Row-sliced dynamic fallback capped at `len` rows.
    DynamicSlice {
        /// Underlying dynamic column.
        col: &'a dyn DynamicColumn,
        /// Capped row count.
        len: usize,
    },
}

impl<'a> ColumnData<'a> {
    /// Returns the number of rows in this column.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Null { len } | Self::DynamicSlice { len, .. } => *len,
            Self::Bool(c) => c.len(),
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
            Self::Str(c) | Self::Json(c) => c.len(),
            Self::Bytes(c) => c.len(),
            Self::Decimal { values, .. } => values.len(),
            Self::Date { values, .. } => values.len(),
            Self::Time { values, .. } => values.len(),
            Self::DateTime { values, .. } => values.len(),
            Self::Uuid { values, .. } => values.len(),
            Self::Dynamic(c) => c.len(),
        }
    }

    /// Returns `true` if the column contains zero rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Truncates this column view to at most `max_len` rows with zero copy.
    #[must_use]
    pub fn truncate(self, max_len: usize) -> Self {
        macro_rules! trunc_prim {
            ($variant:ident, $values:expr, $nulls:expr) => {
                Self::$variant {
                    values: $values.get(..max_len).unwrap_or($values),
                    nulls: $nulls.map(|n| n.truncate(max_len)),
                }
            };
        }

        match self {
            Self::Null { len } => Self::Null {
                len: len.min(max_len),
            },
            Self::Bool(c) => Self::Bool(c.truncate(max_len)),
            Self::I8 { values, nulls } => trunc_prim!(I8, values, nulls),
            Self::I16 { values, nulls } => trunc_prim!(I16, values, nulls),
            Self::I32 { values, nulls } => trunc_prim!(I32, values, nulls),
            Self::I64 { values, nulls } => trunc_prim!(I64, values, nulls),
            Self::I128 { values, nulls } => trunc_prim!(I128, values, nulls),
            Self::U8 { values, nulls } => trunc_prim!(U8, values, nulls),
            Self::U16 { values, nulls } => trunc_prim!(U16, values, nulls),
            Self::U32 { values, nulls } => trunc_prim!(U32, values, nulls),
            Self::U64 { values, nulls } => trunc_prim!(U64, values, nulls),
            Self::U128 { values, nulls } => trunc_prim!(U128, values, nulls),
            Self::F32 { values, nulls } => trunc_prim!(F32, values, nulls),
            Self::F64 { values, nulls } => trunc_prim!(F64, values, nulls),
            Self::Str(c) => Self::Str(c.truncate(max_len)),
            Self::Json(c) => Self::Json(c.truncate(max_len)),
            Self::Bytes(c) => Self::Bytes(c.truncate(max_len)),
            Self::Decimal { values, nulls } => trunc_prim!(Decimal, values, nulls),
            Self::Date { values, nulls } => trunc_prim!(Date, values, nulls),
            Self::Time { values, nulls } => trunc_prim!(Time, values, nulls),
            Self::DateTime { values, nulls } => trunc_prim!(DateTime, values, nulls),
            Self::Uuid { values, nulls } => trunc_prim!(Uuid, values, nulls),
            Self::Dynamic(col) => Self::DynamicSlice {
                col,
                len: col.len().min(max_len),
            },
            Self::DynamicSlice { col, len } => Self::DynamicSlice {
                col,
                len: len.min(max_len),
            },
        }
    }

    /// Returns the underlying dense `&[i64]` slice if this column is non-null `I64`.
    #[must_use]
    pub const fn as_i64_slice(&self) -> Option<&'a [i64]> {
        match self {
            Self::I64 {
                values,
                nulls: None,
            } => Some(values),
            _ => None,
        }
    }

    /// Returns the underlying dense `&[i32]` slice if this column is non-null `I32`.
    #[must_use]
    pub const fn as_i32_slice(&self) -> Option<&'a [i32]> {
        match self {
            Self::I32 {
                values,
                nulls: None,
            } => Some(values),
            _ => None,
        }
    }

    /// Returns the underlying dense `&[f64]` slice if this column is non-null `F64`.
    #[must_use]
    pub const fn as_f64_slice(&self) -> Option<&'a [f64]> {
        match self {
            Self::F64 {
                values,
                nulls: None,
            } => Some(values),
            _ => None,
        }
    }

    /// Returns the underlying dense `&[f32]` slice if this column is non-null `F32`.
    #[must_use]
    pub const fn as_f32_slice(&self) -> Option<&'a [f32]> {
        match self {
            Self::F32 {
                values,
                nulls: None,
            } => Some(values),
            _ => None,
        }
    }

    /// Returns the underlying dense `&[bool]` slice if this column is a non-null `BoolColumn::Slice`.
    #[must_use]
    pub const fn as_bool_slice(&self) -> Option<&'a [bool]> {
        match self {
            Self::Bool(BoolColumn::Slice {
                values,
                nulls: None,
            }) => Some(values),
            _ => None,
        }
    }

    /// Returns the [`StrColumn`] view if this column holds UTF-8 strings.
    #[must_use]
    pub const fn as_str_column(&self) -> Option<StrColumn<'a>> {
        match self {
            Self::Str(col) => Some(*col),
            _ => None,
        }
    }

    /// Returns the [`StrColumn`] view if this column holds raw UTF-8 JSON documents.
    #[must_use]
    pub const fn as_json_column(&self) -> Option<StrColumn<'a>> {
        match self {
            Self::Json(col) => Some(*col),
            _ => None,
        }
    }

    /// Returns the [`BytesColumn`] view if this column holds binary slices.
    #[must_use]
    pub const fn as_bytes_column(&self) -> Option<BytesColumn<'a>> {
        match self {
            Self::Bytes(col) => Some(*col),
            _ => None,
        }
    }

    /// Reads the cell at `row` as a zero-copy [`ValueRef`].
    ///
    /// # Errors
    /// Returns [`ErrorKind::Decode`](crate::ErrorKind::Decode) if `row` is out of bounds or decoding fails.
    pub fn get_value_ref(&self, row: usize) -> Result<ValueRef<'a>> {
        macro_rules! read_prim {
            ($values:expr, $nulls:expr, $variant:ident) => {{
                let Some(&val) = $values.get(row) else {
                    return Err(Error::decode(format!("row index {row} out of bounds")));
                };
                if $nulls.is_some_and(|n| n.is_null(row)) {
                    return Ok(ValueRef::Null);
                }
                Ok(ValueRef::$variant(val))
            }};
        }

        match self {
            Self::Null { len } => {
                if row >= *len {
                    Err(Error::decode(format!("row index {row} out of bounds")))
                } else {
                    Ok(ValueRef::Null)
                }
            }
            Self::Bool(col) => {
                if row >= col.len() {
                    return Err(Error::decode(format!("row index {row} out of bounds")));
                }
                Ok(col.get(row).map_or(ValueRef::Null, ValueRef::Bool))
            }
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
            Self::Str(col) => Ok(col.try_get(row)?.map_or(ValueRef::Null, ValueRef::Str)),
            Self::Json(col) => Ok(col.try_get(row)?.map_or(ValueRef::Null, ValueRef::Json)),
            Self::Bytes(col) => Ok(col.try_get(row)?.map_or(ValueRef::Null, ValueRef::Bytes)),
            Self::Decimal { values, nulls } => read_prim!(values, nulls, Decimal),
            Self::Date { values, nulls } => read_prim!(values, nulls, Date),
            Self::Time { values, nulls } => read_prim!(values, nulls, Time),
            Self::DateTime { values, nulls } => read_prim!(values, nulls, DateTime),
            Self::Uuid { values, nulls } => read_prim!(values, nulls, Uuid),
            Self::Dynamic(col) => col.get_ref(row),
            Self::DynamicSlice { col, len } => {
                if row >= *len {
                    Err(Error::decode(format!("row index {row} out of bounds")))
                } else {
                    col.get_ref(row)
                }
            }
        }
    }
}

/// Lightweight, Arrow-free columnar batch trait exposed by columnar/chunked drivers.
pub trait ColumnBatch: Debug {
    /// Returns the shared schema for this batch.
    fn schema(&self) -> &Arc<ResultSchema>;

    /// Returns the number of rows in this batch.
    fn num_rows(&self) -> usize;

    /// Returns `true` if this batch contains zero rows.
    fn is_empty(&self) -> bool {
        self.num_rows() == 0
    }

    /// Returns the zero-copy typed column view at 0-based `index`.
    ///
    /// # Errors
    /// Returns [`ErrorKind::Decode`](crate::ErrorKind::Decode) if `index` is out of bounds or the column cannot be projected.
    fn column(&self, index: usize) -> Result<ColumnData<'_>>;
}

/// Row-indexed typed reader pre-bound once per [`ColumnBatch`] column, amortizing schema lookup
/// and [`ColumnData`] dispatch across every row in the batch.
pub trait ColumnReader<'a, T> {
    /// Decodes a possibly-NULL value at `row`, returning `Ok(None)` for SQL `NULL`.
    ///
    /// # Errors
    /// Returns an error if `row` is out of bounds or the cell cannot be decoded as `T`.
    fn get_opt(&self, row: usize) -> Result<Option<T>>;

    /// Decodes a non-NULL value at `row`.
    ///
    /// # Errors
    /// Returns an error if `row` is out of bounds, the cell is `NULL`, or decoding fails.
    #[inline]
    fn get(&self, row: usize) -> Result<T> {
        self.get_opt(row)?
            .ok_or_else(|| Error::decode(format!("unexpected NULL at row {row}")))
    }
}

/// Trait binding a Rust type to a specialized [`ColumnReader`] over a [`ColumnData`] slice.
pub trait FromColumn<'a>: Sized {
    /// Pre-bound reader holding direct slice references for this column.
    type Reader: ColumnReader<'a, Self>;

    /// Binds `data` once per batch before scanning rows.
    ///
    /// # Errors
    /// Returns an error if `data` cannot be bound for `Self`.
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader>;
}

/// Trait for high-throughput columnar decoding of typed structs or tuples directly from a
/// [`ColumnBatch`].
///
/// Implementations resolve column indices and bind [`ColumnReader`]s once per batch, eliminating
/// per-row trait dispatch and `ColumnData` matching across every row in the batch.
pub trait FromBatch<'a>: Sized {
    /// Visits every row in `batch`, invoking `f` with each decoded `Self`.
    ///
    /// Supports zero-copy borrowed fields (`&'a str`, `&'a [u8]`) tied to `batch`'s lifetime `'a`.
    ///
    /// # Errors
    /// Returns an error if a required column is missing, any cell fails to decode, or `f` returns
    /// an error.
    fn visit_batch<F>(batch: &'a dyn ColumnBatch, f: F) -> Result<()>
    where
        F: FnMut(Self) -> Result<()>;

    /// Decodes all rows in `batch` and appends them to `out`.
    ///
    /// # Errors
    /// Returns an error if any row fails to decode.
    fn extend_from_batch(batch: &'a dyn ColumnBatch, out: &mut Vec<Self>) -> Result<()> {
        out.reserve(batch.num_rows());
        Self::visit_batch(batch, |item| {
            out.push(item);
            Ok(())
        })
    }
}

#[cold]
#[inline(never)]
fn batch_row_oob(row: usize) -> Error {
    Error::decode(format!("row index {row} out of bounds"))
}

#[cold]
#[inline(never)]
fn batch_unexpected_null(row: usize) -> Error {
    Error::decode(format!("unexpected NULL at row {row}"))
}

/// Generic fallback [`ColumnReader`] delegating to [`FromSql::from_value_ref`].
#[derive(Clone, Copy, Debug)]
pub struct GenericColumnReader<'a, T> {
    data: ColumnData<'a>,
    _marker: PhantomData<fn() -> T>,
}

impl<'a, T: FromSql<'a>> ColumnReader<'a, T> for GenericColumnReader<'a, T> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<T>> {
        match self.data.get_value_ref(row)? {
            ValueRef::Null => Ok(None),
            value => T::from_value_ref(value).map(Some),
        }
    }
}

/// Nullable wrapper [`ColumnReader`] supporting `Option<T>` columns.
#[derive(Clone, Copy, Debug)]
pub struct OptColumnReader<R>(R);

impl<'a, T, R: ColumnReader<'a, T>> ColumnReader<'a, Option<T>> for OptColumnReader<R> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<Option<T>>> {
        self.0.get_opt(row).map(Some)
    }

    #[inline]
    fn get(&self, row: usize) -> Result<Option<T>> {
        self.0.get_opt(row)
    }
}

impl<'a, T: FromColumn<'a>> FromColumn<'a> for Option<T> {
    type Reader = OptColumnReader<T::Reader>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        Ok(OptColumnReader(T::bind(data)?))
    }
}

/// Pre-bound reader for `bool` columns.
#[derive(Clone, Copy, Debug)]
pub enum BoolReader<'a> {
    /// Dense non-null `&[bool]` slice.
    Dense(&'a [bool]),
    /// Nullable `&[bool]` slice.
    Nullable {
        /// Boolean values.
        values: &'a [bool],
        /// Validity buffer.
        nulls: NullBuffer<'a>,
    },
    /// Bit-packed or dynamic fallback.
    Dynamic(ColumnData<'a>),
}

impl<'a> ColumnReader<'a, bool> for BoolReader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<bool>> {
        match self {
            Self::Dense(values) => values
                .get(row)
                .copied()
                .map(Some)
                .ok_or_else(|| batch_row_oob(row)),
            Self::Nullable { values, nulls } => {
                let v = values.get(row).copied().ok_or_else(|| batch_row_oob(row))?;
                if nulls.is_null(row) {
                    Ok(None)
                } else {
                    Ok(Some(v))
                }
            }
            Self::Dynamic(data) => match data.get_value_ref(row)? {
                ValueRef::Null => Ok(None),
                v => bool::from_value_ref(v).map(Some),
            },
        }
    }

    #[inline]
    fn get(&self, row: usize) -> Result<bool> {
        if let Self::Dense(values) = self {
            return values.get(row).copied().ok_or_else(|| batch_row_oob(row));
        }
        self.get_opt(row)?.ok_or_else(|| batch_unexpected_null(row))
    }
}

impl<'a> FromColumn<'a> for bool {
    type Reader = BoolReader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        Ok(match data {
            ColumnData::Bool(BoolColumn::Slice {
                values,
                nulls: None,
            }) => BoolReader::Dense(values),
            ColumnData::Bool(BoolColumn::Slice {
                values,
                nulls: Some(nulls),
            }) => BoolReader::Nullable { values, nulls },
            other => BoolReader::Dynamic(other),
        })
    }
}

/// Pre-bound reader for `i32` columns.
#[derive(Clone, Copy, Debug)]
pub enum I32Reader<'a> {
    /// Dense non-null `&[i32]` slice.
    Dense(&'a [i32]),
    /// Nullable `&[i32]` slice.
    Nullable {
        /// Integer values.
        values: &'a [i32],
        /// Validity buffer.
        nulls: NullBuffer<'a>,
    },
    /// Generic numeric fallback.
    Dynamic(ColumnData<'a>),
}

impl<'a> ColumnReader<'a, i32> for I32Reader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<i32>> {
        match self {
            Self::Dense(values) => values
                .get(row)
                .copied()
                .map(Some)
                .ok_or_else(|| batch_row_oob(row)),
            Self::Nullable { values, nulls } => {
                let v = values.get(row).copied().ok_or_else(|| batch_row_oob(row))?;
                if nulls.is_null(row) {
                    Ok(None)
                } else {
                    Ok(Some(v))
                }
            }
            Self::Dynamic(data) => match data.get_value_ref(row)? {
                ValueRef::Null => Ok(None),
                v => i32::from_value_ref(v).map(Some),
            },
        }
    }

    #[inline]
    fn get(&self, row: usize) -> Result<i32> {
        if let Self::Dense(values) = self {
            return values.get(row).copied().ok_or_else(|| batch_row_oob(row));
        }
        self.get_opt(row)?.ok_or_else(|| batch_unexpected_null(row))
    }
}

impl<'a> FromColumn<'a> for i32 {
    type Reader = I32Reader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        Ok(match data {
            ColumnData::I32 {
                values,
                nulls: None,
            } => I32Reader::Dense(values),
            ColumnData::I32 {
                values,
                nulls: Some(nulls),
            } => I32Reader::Nullable { values, nulls },
            other => I32Reader::Dynamic(other),
        })
    }
}

/// Pre-bound reader for `i64` columns.
#[derive(Clone, Copy, Debug)]
pub enum I64Reader<'a> {
    /// Dense non-null `&[i64]` slice.
    Dense(&'a [i64]),
    /// Nullable `&[i64]` slice.
    Nullable {
        /// Integer values.
        values: &'a [i64],
        /// Validity buffer.
        nulls: NullBuffer<'a>,
    },
    /// Dense non-null `&[i32]` slice widened losslessly.
    DenseI32(&'a [i32]),
    /// Generic numeric fallback.
    Dynamic(ColumnData<'a>),
}

impl<'a> ColumnReader<'a, i64> for I64Reader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<i64>> {
        match self {
            Self::Dense(values) => values
                .get(row)
                .copied()
                .map(Some)
                .ok_or_else(|| batch_row_oob(row)),
            Self::Nullable { values, nulls } => {
                let v = values.get(row).copied().ok_or_else(|| batch_row_oob(row))?;
                if nulls.is_null(row) {
                    Ok(None)
                } else {
                    Ok(Some(v))
                }
            }
            Self::DenseI32(values) => values
                .get(row)
                .copied()
                .map(|v| Some(i64::from(v)))
                .ok_or_else(|| batch_row_oob(row)),
            Self::Dynamic(data) => match data.get_value_ref(row)? {
                ValueRef::Null => Ok(None),
                v => i64::from_value_ref(v).map(Some),
            },
        }
    }

    #[inline]
    fn get(&self, row: usize) -> Result<i64> {
        if let Self::Dense(values) = self {
            return values.get(row).copied().ok_or_else(|| batch_row_oob(row));
        }
        self.get_opt(row)?.ok_or_else(|| batch_unexpected_null(row))
    }
}

impl<'a> FromColumn<'a> for i64 {
    type Reader = I64Reader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        Ok(match data {
            ColumnData::I64 {
                values,
                nulls: None,
            } => I64Reader::Dense(values),
            ColumnData::I64 {
                values,
                nulls: Some(nulls),
            } => I64Reader::Nullable { values, nulls },
            ColumnData::I32 {
                values,
                nulls: None,
            } => I64Reader::DenseI32(values),
            other => I64Reader::Dynamic(other),
        })
    }
}

/// Pre-bound reader for `f32` columns.
#[derive(Clone, Copy, Debug)]
pub enum F32Reader<'a> {
    /// Dense non-null `&[f32]` slice.
    Dense(&'a [f32]),
    /// Nullable `&[f32]` slice.
    Nullable {
        /// Float values.
        values: &'a [f32],
        /// Validity buffer.
        nulls: NullBuffer<'a>,
    },
    /// Generic fallback.
    Dynamic(ColumnData<'a>),
}

impl<'a> ColumnReader<'a, f32> for F32Reader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<f32>> {
        match self {
            Self::Dense(values) => values
                .get(row)
                .copied()
                .map(Some)
                .ok_or_else(|| batch_row_oob(row)),
            Self::Nullable { values, nulls } => {
                let v = values.get(row).copied().ok_or_else(|| batch_row_oob(row))?;
                if nulls.is_null(row) {
                    Ok(None)
                } else {
                    Ok(Some(v))
                }
            }
            Self::Dynamic(data) => match data.get_value_ref(row)? {
                ValueRef::Null => Ok(None),
                v => f32::from_value_ref(v).map(Some),
            },
        }
    }

    #[inline]
    fn get(&self, row: usize) -> Result<f32> {
        if let Self::Dense(values) = self {
            return values.get(row).copied().ok_or_else(|| batch_row_oob(row));
        }
        self.get_opt(row)?.ok_or_else(|| batch_unexpected_null(row))
    }
}

impl<'a> FromColumn<'a> for f32 {
    type Reader = F32Reader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        Ok(match data {
            ColumnData::F32 {
                values,
                nulls: None,
            } => F32Reader::Dense(values),
            ColumnData::F32 {
                values,
                nulls: Some(nulls),
            } => F32Reader::Nullable { values, nulls },
            other => F32Reader::Dynamic(other),
        })
    }
}

/// Pre-bound reader for `f64` columns.
#[derive(Clone, Copy, Debug)]
pub enum F64Reader<'a> {
    /// Dense non-null `&[f64]` slice.
    Dense(&'a [f64]),
    /// Nullable `&[f64]` slice.
    Nullable {
        /// Float values.
        values: &'a [f64],
        /// Validity buffer.
        nulls: NullBuffer<'a>,
    },
    /// Dense non-null `&[f32]` slice widened losslessly.
    DenseF32(&'a [f32]),
    /// Generic fallback.
    Dynamic(ColumnData<'a>),
}

impl<'a> ColumnReader<'a, f64> for F64Reader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<f64>> {
        match self {
            Self::Dense(values) => values
                .get(row)
                .copied()
                .map(Some)
                .ok_or_else(|| batch_row_oob(row)),
            Self::Nullable { values, nulls } => {
                let v = values.get(row).copied().ok_or_else(|| batch_row_oob(row))?;
                if nulls.is_null(row) {
                    Ok(None)
                } else {
                    Ok(Some(v))
                }
            }
            Self::DenseF32(values) => values
                .get(row)
                .copied()
                .map(|v| Some(f64::from(v)))
                .ok_or_else(|| batch_row_oob(row)),
            Self::Dynamic(data) => match data.get_value_ref(row)? {
                ValueRef::Null => Ok(None),
                v => f64::from_value_ref(v).map(Some),
            },
        }
    }

    #[inline]
    fn get(&self, row: usize) -> Result<f64> {
        if let Self::Dense(values) = self {
            return values.get(row).copied().ok_or_else(|| batch_row_oob(row));
        }
        self.get_opt(row)?.ok_or_else(|| batch_unexpected_null(row))
    }
}

impl<'a> FromColumn<'a> for f64 {
    type Reader = F64Reader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        Ok(match data {
            ColumnData::F64 {
                values,
                nulls: None,
            } => F64Reader::Dense(values),
            ColumnData::F64 {
                values,
                nulls: Some(nulls),
            } => F64Reader::Nullable { values, nulls },
            ColumnData::F32 {
                values,
                nulls: None,
            } => F64Reader::DenseF32(values),
            other => F64Reader::Dynamic(other),
        })
    }
}

/// Pre-bound zero-copy reader for UTF-8 string columns.
#[derive(Clone, Copy, Debug)]
pub enum StrReader<'a> {
    /// Dense non-null packed UTF-8 arena (`ColumnChunk`).
    PackedDense {
        /// `len + 1` byte offsets.
        offsets: &'a [usize],
        /// Contiguous validated UTF-8 bytes.
        data: &'a str,
    },
    /// Nullable packed UTF-8 arena (`ColumnChunk`).
    PackedNullable {
        /// `len + 1` byte offsets.
        offsets: &'a [usize],
        /// Contiguous validated UTF-8 bytes.
        data: &'a str,
        /// Validity buffer.
        nulls: NullBuffer<'a>,
    },
    /// Arrow/dynamic string column view.
    Column(StrColumn<'a>),
    /// Generic fallback (e.g., all-null or mixed column).
    Dynamic(ColumnData<'a>),
}

impl<'a> StrReader<'a> {
    #[inline]
    fn read_str_opt(&self, row: usize) -> Result<Option<&'a str>> {
        match self {
            Self::PackedDense { offsets, data } => {
                let start = *offsets.get(row).ok_or_else(|| batch_row_oob(row))?;
                let end = *offsets.get(row + 1).ok_or_else(|| batch_row_oob(row))?;
                data.get(start..end)
                    .map(Some)
                    .ok_or_else(|| batch_row_oob(row))
            }
            Self::PackedNullable {
                offsets,
                data,
                nulls,
            } => {
                let start = *offsets.get(row).ok_or_else(|| batch_row_oob(row))?;
                let end = *offsets.get(row + 1).ok_or_else(|| batch_row_oob(row))?;
                if nulls.is_null(row) {
                    return Ok(None);
                }
                data.get(start..end)
                    .map(Some)
                    .ok_or_else(|| batch_row_oob(row))
            }
            Self::Column(col) => col.try_get(row),
            Self::Dynamic(data) => match data.get_value_ref(row)? {
                ValueRef::Null => Ok(None),
                v => <&str>::from_value_ref(v).map(Some),
            },
        }
    }
}

impl<'a> ColumnReader<'a, &'a str> for StrReader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<&'a str>> {
        self.read_str_opt(row)
    }

    #[inline]
    fn get(&self, row: usize) -> Result<&'a str> {
        if let Self::PackedDense { offsets, data } = self {
            let start = *offsets.get(row).ok_or_else(|| batch_row_oob(row))?;
            let end = *offsets.get(row + 1).ok_or_else(|| batch_row_oob(row))?;
            return data.get(start..end).ok_or_else(|| batch_row_oob(row));
        }
        self.read_str_opt(row)?
            .ok_or_else(|| batch_unexpected_null(row))
    }
}

impl<'a> ColumnReader<'a, String> for StrReader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<String>> {
        Ok(self.read_str_opt(row)?.map(str::to_owned))
    }
}

impl<'a> ColumnReader<'a, Cow<'a, str>> for StrReader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<Cow<'a, str>>> {
        Ok(self.read_str_opt(row)?.map(Cow::Borrowed))
    }
}

impl<'a> FromColumn<'a> for &'a str {
    type Reader = StrReader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        Ok(match data {
            ColumnData::Str(StrColumn::Packed {
                offsets,
                data,
                nulls: None,
            })
            | ColumnData::Json(StrColumn::Packed {
                offsets,
                data,
                nulls: None,
            }) => StrReader::PackedDense { offsets, data },
            ColumnData::Str(StrColumn::Packed {
                offsets,
                data,
                nulls: Some(nulls),
            })
            | ColumnData::Json(StrColumn::Packed {
                offsets,
                data,
                nulls: Some(nulls),
            }) => StrReader::PackedNullable {
                offsets,
                data,
                nulls,
            },
            ColumnData::Str(col) | ColumnData::Json(col) => StrReader::Column(col),
            other => StrReader::Dynamic(other),
        })
    }
}

impl<'a> FromColumn<'a> for String {
    type Reader = StrReader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        <&'a str>::bind(data)
    }
}

impl<'a> FromColumn<'a> for Cow<'a, str> {
    type Reader = StrReader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        <&'a str>::bind(data)
    }
}

/// Pre-bound zero-copy reader for binary byte-slice columns.
#[derive(Clone, Copy, Debug)]
pub enum BytesReader<'a> {
    /// Dense non-null packed byte arena (`ColumnChunk`).
    PackedDense {
        /// `len + 1` byte offsets.
        offsets: &'a [usize],
        /// Contiguous byte buffer.
        data: &'a [u8],
    },
    /// Nullable packed byte arena (`ColumnChunk`).
    PackedNullable {
        /// `len + 1` byte offsets.
        offsets: &'a [usize],
        /// Contiguous byte buffer.
        data: &'a [u8],
        /// Validity buffer.
        nulls: NullBuffer<'a>,
    },
    /// Arrow/dynamic binary column view.
    Column(BytesColumn<'a>),
    /// Generic fallback.
    Dynamic(ColumnData<'a>),
}

impl<'a> BytesReader<'a> {
    #[inline]
    fn read_bytes_opt(&self, row: usize) -> Result<Option<&'a [u8]>> {
        match self {
            Self::PackedDense { offsets, data } => {
                let start = *offsets.get(row).ok_or_else(|| batch_row_oob(row))?;
                let end = *offsets.get(row + 1).ok_or_else(|| batch_row_oob(row))?;
                data.get(start..end)
                    .map(Some)
                    .ok_or_else(|| batch_row_oob(row))
            }
            Self::PackedNullable {
                offsets,
                data,
                nulls,
            } => {
                let start = *offsets.get(row).ok_or_else(|| batch_row_oob(row))?;
                let end = *offsets.get(row + 1).ok_or_else(|| batch_row_oob(row))?;
                if nulls.is_null(row) {
                    return Ok(None);
                }
                data.get(start..end)
                    .map(Some)
                    .ok_or_else(|| batch_row_oob(row))
            }
            Self::Column(col) => col.try_get(row),
            Self::Dynamic(data) => match data.get_value_ref(row)? {
                ValueRef::Null => Ok(None),
                v => <&[u8]>::from_value_ref(v).map(Some),
            },
        }
    }
}

impl<'a> ColumnReader<'a, &'a [u8]> for BytesReader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<&'a [u8]>> {
        self.read_bytes_opt(row)
    }

    #[inline]
    fn get(&self, row: usize) -> Result<&'a [u8]> {
        if let Self::PackedDense { offsets, data } = self {
            let start = *offsets.get(row).ok_or_else(|| batch_row_oob(row))?;
            let end = *offsets.get(row + 1).ok_or_else(|| batch_row_oob(row))?;
            return data.get(start..end).ok_or_else(|| batch_row_oob(row));
        }
        self.read_bytes_opt(row)?
            .ok_or_else(|| batch_unexpected_null(row))
    }
}

impl<'a> ColumnReader<'a, Vec<u8>> for BytesReader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<Vec<u8>>> {
        Ok(self.read_bytes_opt(row)?.map(<[u8]>::to_vec))
    }
}

impl<'a> ColumnReader<'a, Cow<'a, [u8]>> for BytesReader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<Cow<'a, [u8]>>> {
        Ok(self.read_bytes_opt(row)?.map(Cow::Borrowed))
    }
}

impl<'a> FromColumn<'a> for &'a [u8] {
    type Reader = BytesReader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        Ok(match data {
            ColumnData::Bytes(BytesColumn::Packed {
                offsets,
                data,
                nulls: None,
            }) => BytesReader::PackedDense { offsets, data },
            ColumnData::Bytes(BytesColumn::Packed {
                offsets,
                data,
                nulls: Some(nulls),
            }) => BytesReader::PackedNullable {
                offsets,
                data,
                nulls,
            },
            ColumnData::Bytes(col) => BytesReader::Column(col),
            other => BytesReader::Dynamic(other),
        })
    }
}

impl<'a> FromColumn<'a> for Vec<u8> {
    type Reader = BytesReader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        <&'a [u8]>::bind(data)
    }
}

impl<'a> FromColumn<'a> for Cow<'a, [u8]> {
    type Reader = BytesReader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        <&'a [u8]>::bind(data)
    }
}

macro_rules! impl_generic_from_column {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl<'a> FromColumn<'a> for $ty {
                type Reader = GenericColumnReader<'a, Self>;

                #[inline]
                fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
                    Ok(GenericColumnReader {
                        data,
                        _marker: PhantomData,
                    })
                }
            }
        )+
    };
}

/// Pre-bound reader for dynamic [`ValueRef`] columns that yields [`ValueRef::Null`] for SQL
/// `NULL` cells (matching [`FromSql`] semantics for [`ValueRef`]).
#[derive(Clone, Copy, Debug)]
pub struct ValueRefColumnReader<'a> {
    data: ColumnData<'a>,
}

impl<'a> ColumnReader<'a, ValueRef<'a>> for ValueRefColumnReader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<ValueRef<'a>>> {
        match self.data.get_value_ref(row)? {
            ValueRef::Null => Ok(None),
            value => Ok(Some(value)),
        }
    }

    #[inline]
    fn get(&self, row: usize) -> Result<ValueRef<'a>> {
        self.data.get_value_ref(row)
    }
}

impl<'a> FromColumn<'a> for ValueRef<'a> {
    type Reader = ValueRefColumnReader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        Ok(ValueRefColumnReader { data })
    }
}

/// Pre-bound reader for owned [`Value`] columns that yields [`Value::Null`] for SQL `NULL` cells
/// (matching [`FromSql`] semantics for [`Value`]).
#[derive(Clone, Copy, Debug)]
pub struct ValueColumnReader<'a> {
    data: ColumnData<'a>,
}

impl<'a> ColumnReader<'a, Value> for ValueColumnReader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<Value>> {
        match self.data.get_value_ref(row)? {
            ValueRef::Null => Ok(None),
            value => Ok(Some(value.into_owned())),
        }
    }

    #[inline]
    fn get(&self, row: usize) -> Result<Value> {
        self.data.get_value_ref(row).map(ValueRef::into_owned)
    }
}

impl<'a> FromColumn<'a> for Value {
    type Reader = ValueColumnReader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        Ok(ValueColumnReader { data })
    }
}

/// Pre-bound reader for [`serde_json::Value`] columns.
///
/// [`ColumnReader::get`] yields [`serde_json::Value::Null`] for SQL `NULL` cells (matching
/// [`FromSql`] semantics), while [`ColumnReader::get_opt`] returns `Ok(None)` so
/// `Option<serde_json::Value>` distinguishes SQL `NULL` (`None`) from JSON `null`
/// (`Some(serde_json::Value::Null)`).
#[cfg(feature = "json")]
#[derive(Clone, Copy, Debug)]
pub struct JsonValueColumnReader<'a> {
    data: ColumnData<'a>,
}

#[cfg(feature = "json")]
impl<'a> ColumnReader<'a, serde_json::Value> for JsonValueColumnReader<'a> {
    #[inline]
    fn get_opt(&self, row: usize) -> Result<Option<serde_json::Value>> {
        match self.data.get_value_ref(row)? {
            ValueRef::Null => Ok(None),
            value => serde_json::Value::from_value_ref(value).map(Some),
        }
    }

    #[inline]
    fn get(&self, row: usize) -> Result<serde_json::Value> {
        serde_json::Value::from_value_ref(self.data.get_value_ref(row)?)
    }
}

#[cfg(feature = "json")]
impl<'a> FromColumn<'a> for serde_json::Value {
    type Reader = JsonValueColumnReader<'a>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        Ok(JsonValueColumnReader { data })
    }
}

impl<'a, K, V> FromColumn<'a> for IndexMap<K, V>
where
    K: FromSql<'a> + Eq + Hash,
    V: FromSql<'a>,
{
    type Reader = GenericColumnReader<'a, Self>;

    #[inline]
    fn bind(data: ColumnData<'a>) -> Result<Self::Reader> {
        Ok(GenericColumnReader {
            data,
            _marker: PhantomData,
        })
    }
}

impl_generic_from_column!(
    i8,
    i16,
    i128,
    isize,
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    Decimal,
    Date,
    Time,
    DateTime,
    Uuid,
    &'a [Value],
    &'a IndexMap<Value, Value>,
);

macro_rules! impl_from_batch_tuple {
    ($(($idx:tt, $name:ident, $var:ident)),+ $(,)?) => {
        impl<'a, $($name: FromColumn<'a>),+> FromBatch<'a> for ($($name,)+) {
            #[inline]
            fn visit_batch<F>(batch: &'a dyn ColumnBatch, mut f: F) -> Result<()>
            where
                F: FnMut(Self) -> Result<()>,
            {
                let num_rows = batch.num_rows();
                $(
                    let $var = $name::bind(batch.column($idx)?)?;
                )+
                for row in 0..num_rows {
                    f(($(
                        $var.get(row)?,
                    )+))?;
                }
                Ok(())
            }
        }
    };
}

impl_from_batch_tuple!((0, T0, r0));
impl_from_batch_tuple!((0, T0, r0), (1, T1, r1));
impl_from_batch_tuple!((0, T0, r0), (1, T1, r1), (2, T2, r2));
impl_from_batch_tuple!((0, T0, r0), (1, T1, r1), (2, T2, r2), (3, T3, r3));
impl_from_batch_tuple!(
    (0, T0, r0),
    (1, T1, r1),
    (2, T2, r2),
    (3, T3, r3),
    (4, T4, r4)
);
impl_from_batch_tuple!(
    (0, T0, r0),
    (1, T1, r1),
    (2, T2, r2),
    (3, T3, r3),
    (4, T4, r4),
    (5, T5, r5)
);
impl_from_batch_tuple!(
    (0, T0, r0),
    (1, T1, r1),
    (2, T2, r2),
    (3, T3, r3),
    (4, T4, r4),
    (5, T5, r5),
    (6, T6, r6)
);
impl_from_batch_tuple!(
    (0, T0, r0),
    (1, T1, r1),
    (2, T2, r2),
    (3, T3, r3),
    (4, T4, r4),
    (5, T5, r5),
    (6, T6, r6),
    (7, T7, r7)
);
impl_from_batch_tuple!(
    (0, T0, r0),
    (1, T1, r1),
    (2, T2, r2),
    (3, T3, r3),
    (4, T4, r4),
    (5, T5, r5),
    (6, T6, r6),
    (7, T7, r7),
    (8, T8, r8)
);
impl_from_batch_tuple!(
    (0, T0, r0),
    (1, T1, r1),
    (2, T2, r2),
    (3, T3, r3),
    (4, T4, r4),
    (5, T5, r5),
    (6, T6, r6),
    (7, T7, r7),
    (8, T8, r8),
    (9, T9, r9)
);
impl_from_batch_tuple!(
    (0, T0, r0),
    (1, T1, r1),
    (2, T2, r2),
    (3, T3, r3),
    (4, T4, r4),
    (5, T5, r5),
    (6, T6, r6),
    (7, T7, r7),
    (8, T8, r8),
    (9, T9, r9),
    (10, T10, r10)
);
impl_from_batch_tuple!(
    (0, T0, r0),
    (1, T1, r1),
    (2, T2, r2),
    (3, T3, r3),
    (4, T4, r4),
    (5, T5, r5),
    (6, T6, r6),
    (7, T7, r7),
    (8, T8, r8),
    (9, T9, r9),
    (10, T10, r10),
    (11, T11, r11)
);

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    struct TestDynStr(Vec<Option<String>>);

    impl DynamicStrColumn for TestDynStr {
        fn len(&self) -> usize {
            self.0.len()
        }

        fn get(&self, index: usize) -> Option<&str> {
            self.0.get(index).and_then(Option::as_deref)
        }
    }

    #[derive(Debug)]
    struct TestDynBytes(Vec<Option<Vec<u8>>>);

    impl DynamicBytesColumn for TestDynBytes {
        fn len(&self) -> usize {
            self.0.len()
        }

        fn get(&self, index: usize) -> Option<&[u8]> {
            self.0.get(index).and_then(Option::as_deref)
        }
    }

    #[derive(Debug)]
    struct TestDynCol(Vec<Option<i64>>);

    impl DynamicColumn for TestDynCol {
        fn len(&self) -> usize {
            self.0.len()
        }

        fn get_ref(&self, index: usize) -> Result<ValueRef<'_>> {
            match self.0.get(index) {
                Some(Some(v)) => Ok(ValueRef::I64(*v)),
                Some(None) => Ok(ValueRef::Null),
                None => Err(Error::decode(format!("row {index} out of bounds"))),
            }
        }
    }

    #[test]
    fn test_null_buffer_bitmap_and_bools() {
        // Bits: 0b0000_1010 -> with offset 1, indices 0..3 read bits 1(1), 2(0), 3(1)
        let bitmap = NullBuffer::Bitmap {
            bytes: &[0b0000_1010],
            offset: 1,
            len: 3,
        };
        assert!(bitmap.is_valid(0));
        assert!(!bitmap.is_null(0));
        assert!(!bitmap.is_valid(1));
        assert!(bitmap.is_null(1));
        assert!(bitmap.is_valid(2));
        // Out of bounds
        assert!(!bitmap.is_valid(3));
        assert!(bitmap.is_null(3));

        let bools = NullBuffer::Bools(&[true, false, true]);
        assert!(bools.is_valid(0));
        assert!(bools.is_null(1));
        assert!(bools.is_valid(2));
        assert!(!bools.is_valid(5));
        assert!(bools.is_null(5));
    }

    #[test]
    fn test_bool_column_slice_and_bitmap() {
        let nulls = Some(NullBuffer::Bools(&[true, false, true]));
        let slice_col = BoolColumn::Slice {
            values: &[true, true, false],
            nulls,
        };
        assert_eq!(slice_col.len(), 3);
        assert!(!slice_col.is_empty());
        assert_eq!(slice_col.get(0), Some(true));
        assert_eq!(slice_col.get(1), None);
        assert_eq!(slice_col.get(2), Some(false));
        assert_eq!(slice_col.get(3), None);

        let empty_slice = BoolColumn::Slice {
            values: &[],
            nulls: None,
        };
        assert!(empty_slice.is_empty());

        // Bitmap: bits 1(1), 2(0), 3(1) with offset 1
        let bmp_col = BoolColumn::Bitmap {
            bytes: &[0b0000_1010],
            offset: 1,
            len: 3,
            nulls: Some(NullBuffer::Bools(&[true, true, false])),
        };
        assert_eq!(bmp_col.len(), 3);
        assert!(!bmp_col.is_empty());
        assert_eq!(bmp_col.get(0), Some(true));
        assert_eq!(bmp_col.get(1), Some(false));
        assert_eq!(bmp_col.get(2), None);
        assert_eq!(bmp_col.get(3), None);
    }

    #[test]
    fn test_str_column_all_variants() {
        let data = b"hibye";
        let nulls = Some(NullBuffer::Bools(&[true, false]));

        let off32 = StrColumn::Offsets32 {
            offsets: &[0, 2, 5],
            data,
            nulls,
        };
        assert_eq!(off32.len(), 2);
        assert!(!off32.is_empty());
        assert_eq!(off32.get(0), Some("hi"));
        assert_eq!(off32.get(1), None);
        assert_eq!(off32.get(2), None);

        let off64 = StrColumn::Offsets64 {
            offsets: &[0, 2, 5],
            data,
            nulls: None,
        };
        assert_eq!(off64.len(), 2);
        assert_eq!(off64.get(0), Some("hi"));
        assert_eq!(off64.get(1), Some("bye"));
        assert_eq!(off64.get(2), None);

        let off64_null = StrColumn::Offsets64 {
            offsets: &[0, 2, 5],
            data,
            nulls,
        };
        assert_eq!(off64_null.get(1), None);

        let packed = StrColumn::Packed {
            offsets: &[0, 2, 5],
            data: "hibye",
            nulls,
        };
        assert_eq!(packed.len(), 2);
        assert_eq!(packed.get(0), Some("hi"));
        assert_eq!(packed.get(1), None);
        assert_eq!(packed.get(2), None);

        let dyn_impl = TestDynStr(vec![Some("one".to_string()), None]);
        assert!(!dyn_impl.is_empty());
        let dyn_col = StrColumn::Dynamic(&dyn_impl);
        assert_eq!(dyn_col.len(), 2);
        assert_eq!(dyn_col.get(0), Some("one"));
        assert_eq!(dyn_col.get(1), None);
        assert!(dyn_col.try_get(dyn_col.len()).is_err());

        let empty_dyn = TestDynStr(Vec::new());
        assert!(empty_dyn.is_empty());
        assert!(StrColumn::Dynamic(&empty_dyn).is_empty());
    }

    #[test]
    fn test_bytes_column_all_variants() {
        let data = b"abcde";
        let nulls = Some(NullBuffer::Bools(&[true, false]));

        let off32 = BytesColumn::Offsets32 {
            offsets: &[0, 2, 5],
            data,
            nulls,
        };
        assert_eq!(off32.len(), 2);
        assert!(!off32.is_empty());
        assert_eq!(off32.get(0), Some(&b"ab"[..]));
        assert_eq!(off32.get(1), None);
        assert_eq!(off32.get(2), None);

        let off64 = BytesColumn::Offsets64 {
            offsets: &[0, 2, 5],
            data,
            nulls,
        };
        assert_eq!(off64.len(), 2);
        assert_eq!(off64.get(0), Some(&b"ab"[..]));
        assert_eq!(off64.get(1), None);

        let packed = BytesColumn::Packed {
            offsets: &[0, 2, 5],
            data,
            nulls,
        };
        assert_eq!(packed.len(), 2);
        assert_eq!(packed.get(0), Some(&b"ab"[..]));
        assert_eq!(packed.get(1), None);

        let dyn_impl = TestDynBytes(vec![Some(vec![1, 2]), None]);
        assert!(!dyn_impl.is_empty());
        let dyn_col = BytesColumn::Dynamic(&dyn_impl);
        assert_eq!(dyn_col.len(), 2);
        assert_eq!(dyn_col.get(0), Some(&[1u8, 2][..]));
        assert_eq!(dyn_col.get(1), None);
        assert!(dyn_col.try_get(dyn_col.len()).is_err());

        let empty_dyn = TestDynBytes(Vec::new());
        assert!(empty_dyn.is_empty());
        assert!(BytesColumn::Dynamic(&empty_dyn).is_empty());
    }

    fn assert_two_row_columns(cols: Vec<(ColumnData<'_>, ValueRef<'_>)>) -> Result<()> {
        for (col, expected0) in cols {
            assert_eq!(col.len(), 2);
            assert!(!col.is_empty());
            assert_eq!(col.get_value_ref(0)?, expected0);
            assert_eq!(col.get_value_ref(1)?, ValueRef::Null);
            assert!(col.get_value_ref(2).is_err());
        }
        Ok(())
    }

    #[test]
    fn test_column_data_numeric_variants() -> Result<()> {
        let nulls = Some(NullBuffer::Bools(&[true, false]));
        let cols: Vec<(ColumnData<'_>, ValueRef<'_>)> = vec![
            (
                ColumnData::I8 {
                    values: &[1, 2],
                    nulls,
                },
                ValueRef::I8(1),
            ),
            (
                ColumnData::I16 {
                    values: &[1, 2],
                    nulls,
                },
                ValueRef::I16(1),
            ),
            (
                ColumnData::I32 {
                    values: &[1, 2],
                    nulls,
                },
                ValueRef::I32(1),
            ),
            (
                ColumnData::I64 {
                    values: &[1, 2],
                    nulls,
                },
                ValueRef::I64(1),
            ),
            (
                ColumnData::I128 {
                    values: &[1, 2],
                    nulls,
                },
                ValueRef::I128(1),
            ),
            (
                ColumnData::U8 {
                    values: &[1, 2],
                    nulls,
                },
                ValueRef::U8(1),
            ),
            (
                ColumnData::U16 {
                    values: &[1, 2],
                    nulls,
                },
                ValueRef::U16(1),
            ),
            (
                ColumnData::U32 {
                    values: &[1, 2],
                    nulls,
                },
                ValueRef::U32(1),
            ),
            (
                ColumnData::U64 {
                    values: &[1, 2],
                    nulls,
                },
                ValueRef::U64(1),
            ),
            (
                ColumnData::U128 {
                    values: &[1, 2],
                    nulls,
                },
                ValueRef::U128(1),
            ),
            (
                ColumnData::F32 {
                    values: &[1.5, 2.5],
                    nulls,
                },
                ValueRef::F32(1.5),
            ),
            (
                ColumnData::F64 {
                    values: &[1.5, 2.5],
                    nulls,
                },
                ValueRef::F64(1.5),
            ),
        ];
        assert_two_row_columns(cols)
    }

    #[test]
    fn test_column_data_other_variants() -> Result<()> {
        let nulls = Some(NullBuffer::Bools(&[true, false]));
        let dec = Decimal::new(123, 2);
        let date = Date::constant(2025, 1, 2);
        let time = Time::constant(3, 4, 5, 0);
        let dt = DateTime::constant(2025, 1, 2, 3, 4, 5, 0);
        let uuid = Uuid::nil();
        let decs = [dec, dec];
        let dates = [date, date];
        let times = [time, time];
        let dts = [dt, dt];
        let uuids = [uuid, uuid];
        let dyn_col = TestDynCol(vec![Some(7), None]);
        assert!(!dyn_col.is_empty());

        let cols: Vec<(ColumnData<'_>, ValueRef<'_>)> = vec![
            (ColumnData::Null { len: 2 }, ValueRef::Null),
            (
                ColumnData::Bool(BoolColumn::Slice {
                    values: &[true, false],
                    nulls,
                }),
                ValueRef::Bool(true),
            ),
            (
                ColumnData::Str(StrColumn::Packed {
                    offsets: &[0, 2, 4],
                    data: "abcd",
                    nulls,
                }),
                ValueRef::Str("ab"),
            ),
            (
                ColumnData::Json(StrColumn::Packed {
                    offsets: &[0, 2, 4],
                    data: "{}{}",
                    nulls,
                }),
                ValueRef::Json("{}"),
            ),
            (
                ColumnData::Bytes(BytesColumn::Packed {
                    offsets: &[0, 2, 4],
                    data: b"abcd",
                    nulls,
                }),
                ValueRef::Bytes(b"ab"),
            ),
            (
                ColumnData::Decimal {
                    values: &decs,
                    nulls,
                },
                ValueRef::Decimal(dec),
            ),
            (
                ColumnData::Date {
                    values: &dates,
                    nulls,
                },
                ValueRef::Date(date),
            ),
            (
                ColumnData::Time {
                    values: &times,
                    nulls,
                },
                ValueRef::Time(time),
            ),
            (
                ColumnData::DateTime {
                    values: &dts,
                    nulls,
                },
                ValueRef::DateTime(dt),
            ),
            (
                ColumnData::Uuid {
                    values: &uuids,
                    nulls,
                },
                ValueRef::Uuid(uuid),
            ),
            (ColumnData::Dynamic(&dyn_col), ValueRef::I64(7)),
        ];

        assert_two_row_columns(cols)?;

        let empty_null = ColumnData::Null { len: 0 };
        assert!(empty_null.is_empty());
        assert!(empty_null.get_value_ref(0).is_err());
        Ok(())
    }

    #[test]
    fn test_str_and_bytes_column_try_get_errors() {
        let invalid_utf8 = StrColumn::Offsets32 {
            offsets: &[0, 2],
            data: &[0xff, 0xfe],
            nulls: None,
        };
        assert!(matches!(
            invalid_utf8.try_get(0).map_err(Error::into_kind),
            Err(crate::ErrorKind::Decode(_))
        ));

        let bad_offsets = StrColumn::Offsets32 {
            offsets: &[0, 5, 2],
            data: b"hello",
            nulls: None,
        };
        assert!(matches!(
            bad_offsets.try_get(1).map_err(Error::into_kind),
            Err(crate::ErrorKind::Decode(_))
        ));
        assert!(matches!(
            bad_offsets.try_get(99).map_err(Error::into_kind),
            Err(crate::ErrorKind::Decode(_))
        ));

        let bad_bytes = BytesColumn::Offsets64 {
            offsets: &[0, -1],
            data: b"abc",
            nulls: None,
        };
        assert!(matches!(
            bad_bytes.try_get(0).map_err(Error::into_kind),
            Err(crate::ErrorKind::Decode(_))
        ));
    }

    #[test]
    fn test_str_column_invalid_offsets() {
        let cases = [
            StrColumn::Offsets32 {
                offsets: &[-1, 2],
                data: b"ab",
                nulls: None,
            },
            StrColumn::Offsets32 {
                offsets: &[0, -1],
                data: b"ab",
                nulls: None,
            },
            StrColumn::Offsets64 {
                offsets: &[-1, 2],
                data: b"ab",
                nulls: None,
            },
            StrColumn::Offsets64 {
                offsets: &[0, -1],
                data: b"ab",
                nulls: None,
            },
            StrColumn::Offsets64 {
                offsets: &[0, 99],
                data: b"ab",
                nulls: None,
            },
            StrColumn::Packed {
                offsets: &[0, 99],
                data: "ab",
                nulls: None,
            },
        ];
        for col in cases {
            assert!(col.try_get(0).is_err());
        }
    }

    #[test]
    fn test_bytes_column_invalid_offsets() {
        let cases = [
            BytesColumn::Offsets32 {
                offsets: &[-1, 2],
                data: b"ab",
                nulls: None,
            },
            BytesColumn::Offsets32 {
                offsets: &[0, -1],
                data: b"ab",
                nulls: None,
            },
            BytesColumn::Offsets32 {
                offsets: &[0, 99],
                data: b"ab",
                nulls: None,
            },
            BytesColumn::Offsets64 {
                offsets: &[-1, 2],
                data: b"ab",
                nulls: None,
            },
            BytesColumn::Offsets64 {
                offsets: &[0, 99],
                data: b"ab",
                nulls: None,
            },
            BytesColumn::Packed {
                offsets: &[0, 99],
                data: b"ab",
                nulls: None,
            },
        ];
        for col in cases {
            assert!(col.try_get(0).is_err());
        }
    }

    #[test]
    fn test_truncate_all_column_types_and_slice_accessors() -> Result<()> {
        let bmp_nulls = NullBuffer::Bitmap {
            bytes: &[0b0000_0101],
            offset: 0,
            len: 3,
        };
        let trunc_bmp = bmp_nulls.truncate(2);
        assert!(trunc_bmp.is_valid(0));
        assert!(trunc_bmp.is_null(1));
        assert!(trunc_bmp.is_null(2));

        let bool_slice = BoolColumn::Slice {
            values: &[true, false, true],
            nulls: Some(NullBuffer::Bools(&[true, false, true])),
        }
        .truncate(2);
        assert_eq!(bool_slice.len(), 2);

        let bool_bmp = BoolColumn::Bitmap {
            bytes: &[0b0000_0101],
            offset: 0,
            len: 3,
            nulls: Some(bmp_nulls),
        }
        .truncate(2);
        assert_eq!(bool_bmp.len(), 2);

        let dyn_str = TestDynStr(vec![
            Some("a".to_string()),
            Some("b".to_string()),
            Some("c".to_string()),
        ]);
        let str_cols = [
            StrColumn::Offsets32 {
                offsets: &[0, 1, 2, 3],
                data: b"abc",
                nulls: Some(bmp_nulls),
            },
            StrColumn::Offsets64 {
                offsets: &[0, 1, 2, 3],
                data: b"abc",
                nulls: Some(bmp_nulls),
            },
            StrColumn::Packed {
                offsets: &[0, 1, 2, 3],
                data: "abc",
                nulls: Some(bmp_nulls),
            },
            StrColumn::Dynamic(&dyn_str),
        ];
        for col in str_cols {
            let t = col.truncate(2);
            assert_eq!(t.len(), 2);
            assert_eq!(t.try_get(0)?, Some("a"));
            assert!(t.try_get(2).is_err());
            let t2 = t.truncate(1);
            assert_eq!(t2.len(), 1);
            assert!(t2.try_get(1).is_err());
        }

        let dyn_bytes = TestDynBytes(vec![Some(vec![1]), Some(vec![2]), Some(vec![3])]);
        let bytes_cols = [
            BytesColumn::Offsets32 {
                offsets: &[0, 1, 2, 3],
                data: b"abc",
                nulls: Some(bmp_nulls),
            },
            BytesColumn::Offsets64 {
                offsets: &[0, 1, 2, 3],
                data: b"abc",
                nulls: Some(bmp_nulls),
            },
            BytesColumn::Packed {
                offsets: &[0, 1, 2, 3],
                data: b"abc",
                nulls: Some(bmp_nulls),
            },
            BytesColumn::Dynamic(&dyn_bytes),
        ];
        for col in bytes_cols {
            let t = col.truncate(2);
            assert_eq!(t.len(), 2);
            assert!(t.try_get(0)?.is_some());
            assert!(t.try_get(2).is_err());
            let t2 = t.truncate(1);
            assert_eq!(t2.len(), 1);
            assert!(t2.try_get(1).is_err());
        }

        verify_column_data_truncate_numeric(bmp_nulls);
        verify_column_data_truncate_other(bmp_nulls)?;
        verify_column_data_slice_accessors();
        Ok(())
    }

    fn verify_column_data_truncate_numeric(bmp_nulls: NullBuffer<'_>) {
        let nulls = Some(bmp_nulls);
        let cols: Vec<ColumnData<'_>> = vec![
            ColumnData::Null { len: 3 },
            ColumnData::Bool(BoolColumn::Slice {
                values: &[true, false, true],
                nulls,
            }),
            ColumnData::I8 {
                values: &[1, 2, 3],
                nulls,
            },
            ColumnData::I16 {
                values: &[1, 2, 3],
                nulls,
            },
            ColumnData::I32 {
                values: &[1, 2, 3],
                nulls,
            },
            ColumnData::I64 {
                values: &[1, 2, 3],
                nulls,
            },
            ColumnData::I128 {
                values: &[1, 2, 3],
                nulls,
            },
            ColumnData::U8 {
                values: &[1, 2, 3],
                nulls,
            },
            ColumnData::U16 {
                values: &[1, 2, 3],
                nulls,
            },
            ColumnData::U32 {
                values: &[1, 2, 3],
                nulls,
            },
            ColumnData::U64 {
                values: &[1, 2, 3],
                nulls,
            },
            ColumnData::U128 {
                values: &[1, 2, 3],
                nulls,
            },
            ColumnData::F32 {
                values: &[1.0, 2.0, 3.0],
                nulls,
            },
            ColumnData::F64 {
                values: &[1.0, 2.0, 3.0],
                nulls,
            },
        ];
        for col in cols {
            let t = col.truncate(2);
            assert_eq!(t.len(), 2);
            assert!(t.get_value_ref(0).is_ok());
            assert!(t.get_value_ref(2).is_err());
        }
    }

    fn verify_column_data_truncate_other(bmp_nulls: NullBuffer<'_>) -> Result<()> {
        let decs = [Decimal::ONE, Decimal::TWO, Decimal::TEN];
        let dates = [
            Date::constant(2025, 1, 1),
            Date::constant(2025, 1, 2),
            Date::constant(2025, 1, 3),
        ];
        let times = [
            Time::constant(1, 0, 0, 0),
            Time::constant(2, 0, 0, 0),
            Time::constant(3, 0, 0, 0),
        ];
        let dts = [
            DateTime::constant(2025, 1, 1, 1, 0, 0, 0),
            DateTime::constant(2025, 1, 2, 2, 0, 0, 0),
            DateTime::constant(2025, 1, 3, 3, 0, 0, 0),
        ];
        let uuids = [Uuid::nil(), Uuid::nil(), Uuid::nil()];
        let dyn_col = TestDynCol(vec![Some(1), Some(2), Some(3)]);
        let nulls = Some(bmp_nulls);
        let cols: Vec<ColumnData<'_>> = vec![
            ColumnData::Str(StrColumn::Packed {
                offsets: &[0, 1, 2, 3],
                data: "abc",
                nulls,
            }),
            ColumnData::Bytes(BytesColumn::Packed {
                offsets: &[0, 1, 2, 3],
                data: b"abc",
                nulls,
            }),
            ColumnData::Decimal {
                values: &decs,
                nulls,
            },
            ColumnData::Date {
                values: &dates,
                nulls,
            },
            ColumnData::Time {
                values: &times,
                nulls,
            },
            ColumnData::DateTime {
                values: &dts,
                nulls,
            },
            ColumnData::Uuid {
                values: &uuids,
                nulls,
            },
            ColumnData::Dynamic(&dyn_col),
        ];
        for col in cols {
            let t = col.truncate(2);
            assert_eq!(t.len(), 2);
            assert!(t.get_value_ref(0).is_ok());
            assert!(t.get_value_ref(2).is_err());
        }
        let dyn_slice = ColumnData::Dynamic(&dyn_col).truncate(2).truncate(1);
        assert_eq!(dyn_slice.len(), 1);
        assert_eq!(dyn_slice.get_value_ref(0)?, ValueRef::I64(1));
        assert!(dyn_slice.get_value_ref(1).is_err());
        Ok(())
    }

    fn verify_column_data_slice_accessors() {
        let null_col = ColumnData::Null { len: 1 };
        assert!(null_col.as_i64_slice().is_none());
        assert!(null_col.as_i32_slice().is_none());
        assert!(null_col.as_f64_slice().is_none());
        assert!(null_col.as_f32_slice().is_none());
        assert!(null_col.as_bool_slice().is_none());
        assert!(null_col.as_str_column().is_none());
        assert!(null_col.as_bytes_column().is_none());
        assert_eq!(
            ColumnData::I32 {
                values: &[1, 2],
                nulls: None,
            }
            .as_i32_slice(),
            Some(&[1, 2][..])
        );
        assert!(
            ColumnData::F64 {
                values: &[1.5],
                nulls: None,
            }
            .as_f64_slice()
            .is_some()
        );
        assert!(
            ColumnData::F32 {
                values: &[1.5],
                nulls: None,
            }
            .as_f32_slice()
            .is_some()
        );
        assert_eq!(
            ColumnData::Bool(BoolColumn::Slice {
                values: &[true],
                nulls: None,
            })
            .as_bool_slice(),
            Some(&[true][..])
        );
        assert!(
            ColumnData::Str(StrColumn::Packed {
                offsets: &[0, 1],
                data: "a",
                nulls: None,
            })
            .as_str_column()
            .is_some()
        );
        assert!(
            ColumnData::Bytes(BytesColumn::Packed {
                offsets: &[0, 1],
                data: b"a",
                nulls: None,
            })
            .as_bytes_column()
            .is_some()
        );
    }

    #[test]
    fn test_bool_and_opt_column_readers() -> Result<()> {
        let nulls = NullBuffer::Bools(&[true, false]);
        let r_dense = bool::bind(ColumnData::Bool(BoolColumn::Slice {
            values: &[true, false],
            nulls: None,
        }))?;
        assert!(r_dense.get(0)?);
        assert_eq!(r_dense.get_opt(1)?, Some(false));
        assert!(r_dense.get(5).is_err());
        assert!(r_dense.get_opt(5).is_err());

        let r_null = bool::bind(ColumnData::Bool(BoolColumn::Slice {
            values: &[true, false],
            nulls: Some(nulls),
        }))?;
        assert!(r_null.get(0)?);
        assert_eq!(r_null.get_opt(1)?, None);
        assert!(r_null.get(1).is_err());
        assert!(r_null.get_opt(5).is_err());

        let r_dyn = bool::bind(ColumnData::Bool(BoolColumn::Bitmap {
            bytes: &[0b0000_0001],
            offset: 0,
            len: 2,
            nulls: Some(nulls),
        }))?;
        assert!(r_dyn.get(0)?);
        assert_eq!(r_dyn.get_opt(1)?, None);
        assert!(r_dyn.get(1).is_err());

        let opt_reader =
            <Option<bool> as FromColumn<'_>>::bind(ColumnData::Bool(BoolColumn::Slice {
                values: &[true, false],
                nulls: Some(nulls),
            }))?;
        assert_eq!(opt_reader.get_opt(0)?, Some(Some(true)));
        assert_eq!(opt_reader.get_opt(1)?, Some(None));
        Ok(())
    }

    #[test]
    fn test_int_column_readers() -> Result<()> {
        let nulls = NullBuffer::Bools(&[true, false]);

        let i32_dense = i32::bind(ColumnData::I32 {
            values: &[10, 20],
            nulls: None,
        })?;
        assert_eq!(i32_dense.get(0)?, 10);
        assert_eq!(i32_dense.get_opt(1)?, Some(20));
        assert!(i32_dense.get(5).is_err());
        assert!(i32_dense.get_opt(5).is_err());

        let i32_null = i32::bind(ColumnData::I32 {
            values: &[10, 20],
            nulls: Some(nulls),
        })?;
        assert_eq!(i32_null.get(0)?, 10);
        assert_eq!(i32_null.get_opt(1)?, None);
        assert!(i32_null.get(1).is_err());

        let i32_dyn = i32::bind(ColumnData::I16 {
            values: &[7, 8],
            nulls: Some(nulls),
        })?;
        assert_eq!(i32_dyn.get(0)?, 7);
        assert_eq!(i32_dyn.get_opt(1)?, None);
        assert!(i32_dyn.get(1).is_err());

        let i64_dense = i64::bind(ColumnData::I64 {
            values: &[100, 200],
            nulls: None,
        })?;
        assert_eq!(i64_dense.get(0)?, 100);
        assert_eq!(i64_dense.get_opt(1)?, Some(200));
        assert!(i64_dense.get(5).is_err());
        assert!(i64_dense.get_opt(5).is_err());

        let i64_null = i64::bind(ColumnData::I64 {
            values: &[100, 200],
            nulls: Some(nulls),
        })?;
        assert_eq!(i64_null.get(0)?, 100);
        assert_eq!(i64_null.get_opt(1)?, None);
        assert!(i64_null.get(1).is_err());

        let i64_from_i32 = i64::bind(ColumnData::I32 {
            values: &[5, 6],
            nulls: None,
        })?;
        assert_eq!(i64_from_i32.get(0)?, 5);
        assert_eq!(i64_from_i32.get_opt(1)?, Some(6));
        assert!(i64_from_i32.get_opt(5).is_err());

        let i64_dyn = i64::bind(ColumnData::I16 {
            values: &[9, 10],
            nulls: Some(nulls),
        })?;
        assert_eq!(i64_dyn.get(0)?, 9);
        assert_eq!(i64_dyn.get_opt(1)?, None);
        assert!(i64_dyn.get(1).is_err());

        verify_float_str_and_bytes_readers(nulls)
    }

    fn verify_float_str_and_bytes_readers(nulls: NullBuffer<'_>) -> Result<()> {
        // F32Reader: Dense, Nullable, Dynamic
        let f32_dense = f32::bind(ColumnData::F32 {
            values: &[1.5, 2.5],
            nulls: None,
        })?;
        assert_eq!(f32_dense.get(0)?.to_bits(), 1.5f32.to_bits());
        assert_eq!(
            f32_dense.get_opt(1)?.map(f32::to_bits),
            Some(2.5f32.to_bits())
        );
        assert!(f32_dense.get(5).is_err());
        assert!(f32_dense.get_opt(5).is_err());

        let f32_null = f32::bind(ColumnData::F32 {
            values: &[1.5, 2.5],
            nulls: Some(nulls),
        })?;
        assert_eq!(f32_null.get(0)?.to_bits(), 1.5f32.to_bits());
        assert_eq!(f32_null.get_opt(1)?, None);
        assert!(f32_null.get(1).is_err());

        let f32_dyn = f32::bind(ColumnData::I16 {
            values: &[3, 4],
            nulls: Some(nulls),
        })?;
        assert_eq!(f32_dyn.get(0)?.to_bits(), 3.0f32.to_bits());
        assert_eq!(f32_dyn.get_opt(1)?, None);
        assert!(f32_dyn.get(1).is_err());

        // F64Reader: Dense, Nullable, DenseF32, Dynamic
        let f64_dense = f64::bind(ColumnData::F64 {
            values: &[1.5, 2.5],
            nulls: None,
        })?;
        assert_eq!(f64_dense.get(0)?.to_bits(), 1.5f64.to_bits());
        assert_eq!(
            f64_dense.get_opt(1)?.map(f64::to_bits),
            Some(2.5f64.to_bits())
        );
        assert!(f64_dense.get(5).is_err());
        assert!(f64_dense.get_opt(5).is_err());

        let f64_null = f64::bind(ColumnData::F64 {
            values: &[1.5, 2.5],
            nulls: Some(nulls),
        })?;
        assert_eq!(f64_null.get(0)?.to_bits(), 1.5f64.to_bits());
        assert_eq!(f64_null.get_opt(1)?, None);
        assert!(f64_null.get(1).is_err());

        let f64_from_f32 = f64::bind(ColumnData::F32 {
            values: &[1.5, 2.5],
            nulls: None,
        })?;
        assert_eq!(f64_from_f32.get(0)?.to_bits(), 1.5f64.to_bits());
        assert_eq!(
            f64_from_f32.get_opt(1)?.map(f64::to_bits),
            Some(2.5f64.to_bits())
        );
        assert!(f64_from_f32.get_opt(5).is_err());

        let f64_dyn = f64::bind(ColumnData::I32 {
            values: &[4, 5],
            nulls: Some(nulls),
        })?;
        assert_eq!(f64_dyn.get(0)?.to_bits(), 4.0f64.to_bits());
        assert_eq!(f64_dyn.get_opt(1)?, None);
        assert!(f64_dyn.get(1).is_err());

        verify_str_readers(nulls)?;
        verify_bytes_and_value_readers(nulls)
    }

    fn verify_str_readers(nulls: NullBuffer<'_>) -> Result<()> {
        let str_dense = <&str as FromColumn<'_>>::bind(ColumnData::Str(StrColumn::Packed {
            offsets: &[0, 2, 5],
            data: "hibye",
            nulls: None,
        }))?;
        assert_eq!(ColumnReader::<&str>::get(&str_dense, 0)?, "hi");
        assert_eq!(ColumnReader::<&str>::get_opt(&str_dense, 1)?, Some("bye"));
        assert!(ColumnReader::<&str>::get(&str_dense, 5).is_err());
        assert!(ColumnReader::<&str>::get_opt(&str_dense, 5).is_err());

        let str_null = <&str as FromColumn<'_>>::bind(ColumnData::Str(StrColumn::Packed {
            offsets: &[0, 2, 5],
            data: "hibye",
            nulls: Some(nulls),
        }))?;
        assert_eq!(ColumnReader::<&str>::get(&str_null, 0)?, "hi");
        assert_eq!(ColumnReader::<&str>::get_opt(&str_null, 1)?, None);
        assert!(ColumnReader::<&str>::get(&str_null, 1).is_err());

        // Bad packed offsets inside StrReader PackedDense & PackedNullable
        let bad_str_dense = <&str as FromColumn<'_>>::bind(ColumnData::Str(StrColumn::Packed {
            offsets: &[0, 99],
            data: "hi",
            nulls: None,
        }))?;
        assert!(ColumnReader::<&str>::get_opt(&bad_str_dense, 0).is_err());
        let bad_str_null = <&str as FromColumn<'_>>::bind(ColumnData::Str(StrColumn::Packed {
            offsets: &[0, 99],
            data: "hi",
            nulls: Some(nulls),
        }))?;
        assert!(ColumnReader::<&str>::get_opt(&bad_str_null, 0).is_err());

        let str_col = <&str as FromColumn<'_>>::bind(ColumnData::Str(StrColumn::Offsets32 {
            offsets: &[0, 2, 5],
            data: b"hibye",
            nulls: Some(nulls),
        }))?;
        assert_eq!(ColumnReader::<&str>::get(&str_col, 0)?, "hi");
        assert_eq!(ColumnReader::<&str>::get_opt(&str_col, 1)?, None);

        let str_dyn = <&str as FromColumn<'_>>::bind(ColumnData::I32 {
            values: &[1, 2],
            nulls: Some(nulls),
        })?;
        assert!(ColumnReader::<&str>::get(&str_dyn, 0).is_err());
        assert_eq!(ColumnReader::<&str>::get_opt(&str_dyn, 1)?, None);

        let cow_str = <Cow<'_, str> as FromColumn<'_>>::bind(ColumnData::Str(StrColumn::Packed {
            offsets: &[0, 2],
            data: "hi",
            nulls: None,
        }))?;
        assert_eq!(
            ColumnReader::<Cow<'_, str>>::get_opt(&cow_str, 0)?,
            Some(Cow::Borrowed("hi"))
        );
        Ok(())
    }

    fn verify_bytes_and_value_readers(nulls: NullBuffer<'_>) -> Result<()> {
        let bytes_dense =
            <&[u8] as FromColumn<'_>>::bind(ColumnData::Bytes(BytesColumn::Packed {
                offsets: &[0, 2, 5],
                data: b"abcde",
                nulls: None,
            }))?;
        assert_eq!(ColumnReader::<&[u8]>::get(&bytes_dense, 0)?, b"ab");
        assert_eq!(
            ColumnReader::<&[u8]>::get_opt(&bytes_dense, 1)?,
            Some(&b"cde"[..])
        );
        assert!(ColumnReader::<&[u8]>::get(&bytes_dense, 5).is_err());
        assert!(ColumnReader::<&[u8]>::get_opt(&bytes_dense, 5).is_err());

        let bytes_null = <&[u8] as FromColumn<'_>>::bind(ColumnData::Bytes(BytesColumn::Packed {
            offsets: &[0, 2, 5],
            data: b"abcde",
            nulls: Some(nulls),
        }))?;
        assert_eq!(ColumnReader::<&[u8]>::get(&bytes_null, 0)?, b"ab");
        assert_eq!(ColumnReader::<&[u8]>::get_opt(&bytes_null, 1)?, None);
        assert!(ColumnReader::<&[u8]>::get(&bytes_null, 1).is_err());

        let bad_bytes_dense =
            <&[u8] as FromColumn<'_>>::bind(ColumnData::Bytes(BytesColumn::Packed {
                offsets: &[0, 99],
                data: b"ab",
                nulls: None,
            }))?;
        assert!(ColumnReader::<&[u8]>::get_opt(&bad_bytes_dense, 0).is_err());
        let bad_bytes_null =
            <&[u8] as FromColumn<'_>>::bind(ColumnData::Bytes(BytesColumn::Packed {
                offsets: &[0, 99],
                data: b"ab",
                nulls: Some(nulls),
            }))?;
        assert!(ColumnReader::<&[u8]>::get_opt(&bad_bytes_null, 0).is_err());

        let bytes_col =
            <&[u8] as FromColumn<'_>>::bind(ColumnData::Bytes(BytesColumn::Offsets32 {
                offsets: &[0, 2, 5],
                data: b"abcde",
                nulls: Some(nulls),
            }))?;
        assert_eq!(ColumnReader::<&[u8]>::get(&bytes_col, 0)?, b"ab");
        assert_eq!(ColumnReader::<&[u8]>::get_opt(&bytes_col, 1)?, None);

        let bytes_dyn = <&[u8] as FromColumn<'_>>::bind(ColumnData::I32 {
            values: &[1, 2],
            nulls: Some(nulls),
        })?;
        assert!(ColumnReader::<&[u8]>::get(&bytes_dyn, 0).is_err());
        assert_eq!(ColumnReader::<&[u8]>::get_opt(&bytes_dyn, 1)?, None);

        let vec_bytes =
            <Vec<u8> as FromColumn<'_>>::bind(ColumnData::Bytes(BytesColumn::Packed {
                offsets: &[0, 2],
                data: b"ab",
                nulls: None,
            }))?;
        assert_eq!(
            ColumnReader::<Vec<u8>>::get_opt(&vec_bytes, 0)?,
            Some(vec![b'a', b'b'])
        );

        let cow_bytes =
            <Cow<'_, [u8]> as FromColumn<'_>>::bind(ColumnData::Bytes(BytesColumn::Packed {
                offsets: &[0, 2],
                data: b"ab",
                nulls: None,
            }))?;
        assert_eq!(
            ColumnReader::<Cow<'_, [u8]>>::get_opt(&cow_bytes, 0)?,
            Some(Cow::Borrowed(&b"ab"[..]))
        );

        // GenericColumnReader default get() NULL error + ValueRef/Value get_opt
        let i16_reader = i16::bind(ColumnData::Null { len: 1 })?;
        assert!(i16_reader.get(0).is_err());

        let vref_r = <ValueRef<'_> as FromColumn<'_>>::bind(ColumnData::I64 {
            values: &[7, 8],
            nulls: Some(nulls),
        })?;
        assert_eq!(vref_r.get_opt(0)?, Some(ValueRef::I64(7)));
        assert_eq!(vref_r.get_opt(1)?, None);

        let val_r = <Value as FromColumn<'_>>::bind(ColumnData::I64 {
            values: &[7, 8],
            nulls: Some(nulls),
        })?;
        assert_eq!(val_r.get_opt(0)?, Some(Value::I64(7)));
        assert_eq!(val_r.get_opt(1)?, None);

        // FromBatch visitor error propagation
        let schema = ResultSchema::from_names(["id"]);
        let mut chunk = crate::ColumnChunk::with_capacity(schema, 1);
        chunk.push_cell(0, ValueRef::I64(1));
        chunk.finish_row();
        let err = <(i64,) as FromBatch<'_>>::visit_batch(&chunk, |_| Err(Error::decode("stop")));
        assert!(err.is_err());
        Ok(())
    }

    #[test]
    fn test_value_readers_allow_null_and_collection_from_column() -> Result<()> {
        let schema = ResultSchema::from_names(["id", "arr", "map"]);
        let mut chunk = crate::ColumnChunk::with_capacity(schema, 2);
        let arr_val = Value::Array(vec![Value::I64(10), Value::I64(20)]);
        let mut map = IndexMap::new();
        map.insert(Value::String("k".to_string()), Value::I64(7));
        let map_val = Value::map(map);

        chunk.push_cell(0, ValueRef::Null);
        chunk.push_cell(1, arr_val.as_ref());
        chunk.push_cell(2, map_val.as_ref());
        chunk.finish_row();

        chunk.push_cell(0, ValueRef::I64(42));
        chunk.push_cell(1, ValueRef::Null);
        chunk.push_cell(2, ValueRef::Null);
        chunk.finish_row();

        // Value and ValueRef readers decode NULL rows as Value::Null / ValueRef::Null
        let mut owned_vals: Vec<(Value,)> = Vec::new();
        <(Value,) as FromBatch<'_>>::visit_batch(&chunk, |row| {
            owned_vals.push(row);
            Ok(())
        })?;
        assert_eq!(owned_vals, vec![(Value::Null,), (Value::I64(42),)]);

        let vref_reader = <ValueRef<'_> as FromColumn<'_>>::bind(chunk.column(0)?)?;
        assert_eq!(vref_reader.get(0)?, ValueRef::Null);
        assert_eq!(vref_reader.get(1)?, ValueRef::I64(42));
        assert_eq!(vref_reader.get_opt(0)?, None);

        // FromColumn for &[Value], &IndexMap<Value, Value>, IndexMap<String, i64>
        let arr_reader = <&[Value] as FromColumn<'_>>::bind(chunk.column(1)?)?;
        assert_eq!(arr_reader.get(0)?, &[Value::I64(10), Value::I64(20)]);
        assert_eq!(arr_reader.get_opt(1)?, None);

        let map_ref_reader = <&IndexMap<Value, Value> as FromColumn<'_>>::bind(chunk.column(2)?)?;
        assert_eq!(map_ref_reader.get(0)?.len(), 1);
        assert_eq!(map_ref_reader.get_opt(1)?, None);

        let map_owned_reader = <IndexMap<String, i64> as FromColumn<'_>>::bind(chunk.column(2)?)?;
        assert_eq!(map_owned_reader.get(0)?.get("k"), Some(&7));
        assert_eq!(map_owned_reader.get_opt(1)?, None);
        Ok(())
    }

    #[cfg(feature = "json")]
    #[test]
    fn test_serde_json_from_column_and_from_sql() -> Result<()> {
        let json_schema = ResultSchema::from_names(["j"]);
        let mut jchunk = crate::ColumnChunk::with_capacity(json_schema, 4);
        jchunk.push_cell(0, ValueRef::Json(r#"{"x":1}"#));
        jchunk.finish_row();
        jchunk.push_cell(0, ValueRef::Null);
        jchunk.finish_row();
        jchunk.push_cell(0, ValueRef::Json("null"));
        jchunk.finish_row();
        jchunk.push_cell(0, ValueRef::Json(r#"[1,"two"]"#));
        jchunk.finish_row();

        let col = jchunk.column(0)?;
        assert!(col.as_json_column().is_some());
        assert!(col.as_str_column().is_none());

        // Non-optional serde_json::Value decodes SQL NULL to Value::Null (matching FromSql)
        let jreader = <serde_json::Value as FromColumn<'_>>::bind(col)?;
        assert_eq!(jreader.get(0)?, serde_json::json!({"x": 1}));
        assert_eq!(jreader.get(1)?, serde_json::Value::Null);
        assert_eq!(jreader.get(2)?, serde_json::Value::Null);
        assert_eq!(jreader.get(3)?, serde_json::json!([1, "two"]));

        // Option<serde_json::Value> distinguishes SQL NULL (None) from JSON "null" (Some(Null))
        let opt_reader = <Option<serde_json::Value> as FromColumn<'_>>::bind(col)?;
        assert_eq!(opt_reader.get(0)?, Some(serde_json::json!({"x": 1})));
        assert_eq!(opt_reader.get(1)?, None);
        assert_eq!(opt_reader.get(2)?, Some(serde_json::Value::Null));
        assert_eq!(opt_reader.get(3)?, Some(serde_json::json!([1, "two"])));

        // FromBatch tuple decoding with both serde_json::Value and Option<serde_json::Value>
        let mut decoded_vals = Vec::new();
        <(serde_json::Value,) as FromBatch<'_>>::visit_batch(&jchunk, |(v,)| {
            decoded_vals.push(v);
            Ok(())
        })?;
        assert_eq!(
            decoded_vals,
            vec![
                serde_json::json!({"x": 1}),
                serde_json::Value::Null,
                serde_json::Value::Null,
                serde_json::json!([1, "two"]),
            ]
        );

        let mut decoded_opts = Vec::new();
        <(Option<serde_json::Value>,) as FromBatch<'_>>::visit_batch(&jchunk, |(v,)| {
            decoded_opts.push(v);
            Ok(())
        })?;
        assert_eq!(
            decoded_opts,
            vec![
                Some(serde_json::json!({"x": 1})),
                None,
                Some(serde_json::Value::Null),
                Some(serde_json::json!([1, "two"])),
            ]
        );

        // Also test all-NULL column with serde_json::Value
        let null_schema = ResultSchema::from_names(["n"]);
        let mut null_chunk = crate::ColumnChunk::with_capacity(null_schema, 1);
        null_chunk.push_cell(0, ValueRef::Null);
        null_chunk.finish_row();
        let mut null_rows = Vec::new();
        <(serde_json::Value,) as FromBatch<'_>>::visit_batch(&null_chunk, |(v,)| {
            null_rows.push(v);
            Ok(())
        })?;
        assert_eq!(null_rows, vec![serde_json::Value::Null]);

        // StrReader fast-path works on ColumnData::Json
        let str_reader = <&str as FromColumn<'_>>::bind(jchunk.column(0)?)?;
        assert_eq!(
            <StrReader<'_> as ColumnReader<'_, &str>>::get(&str_reader, 0)?,
            r#"{"x":1}"#
        );
        assert_eq!(
            <StrReader<'_> as ColumnReader<'_, &str>>::get_opt(&str_reader, 1)?,
            None
        );
        assert_eq!(
            <StrReader<'_> as ColumnReader<'_, &str>>::get(&str_reader, 2)?,
            "null"
        );

        assert_eq!(
            <serde_json::Value as FromSql>::from_value_ref(ValueRef::Json(r#"{"x":2}"#))?,
            serde_json::json!({"x": 2})
        );
        Ok(())
    }

    #[test]
    fn test_opt_reader_and_string_from_column() -> Result<()> {
        let vals = [10i32, 20];
        let opt_reader = <Option<i32> as FromColumn>::bind(ColumnData::I32 {
            values: &vals,
            nulls: None,
        })?;
        assert_eq!(ColumnReader::<Option<i32>>::get(&opt_reader, 0)?, Some(10));

        let offsets = [0usize, 2, 5];
        let str_reader = <String as FromColumn>::bind(ColumnData::Str(StrColumn::Packed {
            offsets: &offsets,
            data: "hibye",
            nulls: None,
        }))?;
        assert_eq!(
            ColumnReader::<String>::get_opt(&str_reader, 1)?,
            Some("bye".to_string())
        );
        Ok(())
    }

    #[cfg(feature = "derive")]
    #[test]
    fn test_derive_from_row_and_from_batch_raw_ident_and_default_generics() -> Result<()> {
        #[derive(Debug, PartialEq, crate::FromRow, crate::FromBatch)]
        #[rsql(crate = "crate")]
        struct Record<T: for<'a> FromSql<'a> + for<'a> FromColumn<'a> = i64, const N: usize = 2> {
            r#type: String,
            val: T,
            raw: Value,
            #[rsql(skip)]
            marker: PhantomData<[u8; N]>,
        }

        let schema = ResultSchema::from_names(["type", "val", "raw"]);
        let row = crate::OwnedRow::new(
            Arc::clone(&schema),
            vec![
                Value::String("event".to_string()),
                Value::I64(99),
                Value::Null,
            ],
        );
        let decoded: Record = <Record as crate::FromRow<'_>>::from_row(&row)?;
        assert_eq!(
            decoded,
            Record {
                r#type: "event".to_string(),
                val: 99,
                raw: Value::Null,
                marker: PhantomData,
            }
        );

        let mut chunk = crate::ColumnChunk::with_capacity(schema, 2);
        chunk.push_cell(0, ValueRef::Str("alpha"));
        chunk.push_cell(1, ValueRef::I64(1));
        chunk.push_cell(2, ValueRef::Null);
        chunk.finish_row();
        chunk.push_cell(0, ValueRef::Str("beta"));
        chunk.push_cell(1, ValueRef::I64(2));
        chunk.push_cell(2, ValueRef::I64(7));
        chunk.finish_row();

        let mut rows: Vec<Record> = Vec::new();
        <Record as FromBatch<'_>>::visit_batch(&chunk, |rec| {
            rows.push(rec);
            Ok(())
        })?;
        assert_eq!(
            rows,
            vec![
                Record {
                    r#type: "alpha".to_string(),
                    val: 1,
                    raw: Value::Null,
                    marker: PhantomData,
                },
                Record {
                    r#type: "beta".to_string(),
                    val: 2,
                    raw: Value::I64(7),
                    marker: PhantomData,
                },
            ]
        );

        let json_col = ColumnData::Json(StrColumn::Packed {
            offsets: &[0, 2, 4],
            data: "{}{}",
            nulls: None,
        });
        assert!(json_col.as_json_column().is_some());
        assert_eq!(json_col.truncate(1).len(), 1);
        assert!(ColumnData::Null { len: 1 }.as_json_column().is_none());
        Ok(())
    }
}
