use crate::error::{Error, Result};
use crate::schema::ResultSchema;
use crate::value::ValueRef;
use jiff::civil::{Date, DateTime, Time};
use rust_decimal::Decimal;
use std::fmt::Debug;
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
    /// Returns [`Error::Decode`] if decoding fails or `index` is out of bounds.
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
        }
    }

    /// Returns `true` if this column has zero rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the string at `index`, or `None` if `NULL` or out of bounds.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&'a str> {
        match self {
            Self::Offsets32 {
                offsets,
                data,
                nulls,
            } => {
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return None;
                }
                let start = usize::try_from(*offsets.get(index)?).ok()?;
                let end = usize::try_from(*offsets.get(index + 1)?).ok()?;
                std::str::from_utf8(data.get(start..end)?).ok()
            }
            Self::Offsets64 {
                offsets,
                data,
                nulls,
            } => {
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return None;
                }
                let start = usize::try_from(*offsets.get(index)?).ok()?;
                let end = usize::try_from(*offsets.get(index + 1)?).ok()?;
                std::str::from_utf8(data.get(start..end)?).ok()
            }
            Self::Packed {
                offsets,
                data,
                nulls,
            } => {
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return None;
                }
                let start = *offsets.get(index)?;
                let end = *offsets.get(index + 1)?;
                data.get(start..end)
            }
            Self::Dynamic(col) => col.get(index),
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
        }
    }

    /// Returns `true` if this column has zero rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the byte slice at `index`, or `None` if `NULL` or out of bounds.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<&'a [u8]> {
        match self {
            Self::Offsets32 {
                offsets,
                data,
                nulls,
            } => {
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return None;
                }
                let start = usize::try_from(*offsets.get(index)?).ok()?;
                let end = usize::try_from(*offsets.get(index + 1)?).ok()?;
                data.get(start..end)
            }
            Self::Offsets64 {
                offsets,
                data,
                nulls,
            } => {
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return None;
                }
                let start = usize::try_from(*offsets.get(index)?).ok()?;
                let end = usize::try_from(*offsets.get(index + 1)?).ok()?;
                data.get(start..end)
            }
            Self::Packed {
                offsets,
                data,
                nulls,
            } => {
                if nulls.is_some_and(|n| n.is_null(index)) {
                    return None;
                }
                let start = *offsets.get(index)?;
                let end = *offsets.get(index + 1)?;
                data.get(start..end)
            }
            Self::Dynamic(col) => col.get(index),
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
}

impl<'a> ColumnData<'a> {
    /// Returns the number of rows in this column.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Null { len } => *len,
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
            Self::Str(c) => c.len(),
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

    /// Reads the cell at `row` as a zero-copy [`ValueRef`].
    ///
    /// # Errors
    /// Returns [`Error::Decode`] if `row` is out of bounds or decoding fails.
    pub fn get_value_ref(&self, row: usize) -> Result<ValueRef<'a>> {
        macro_rules! read_prim {
            ($values:expr, $nulls:expr, $variant:ident) => {{
                if row >= $values.len() {
                    return Err(Error::Decode(format!("row index {row} out of bounds")));
                }
                if $nulls.is_some_and(|n| n.is_null(row)) {
                    return Ok(ValueRef::Null);
                }
                let val = $values
                    .get(row)
                    .copied()
                    .ok_or_else(|| Error::Decode(format!("row index {row} out of bounds")))?;
                Ok(ValueRef::$variant(val))
            }};
        }

        match self {
            Self::Null { len } => {
                if row >= *len {
                    Err(Error::Decode(format!("row index {row} out of bounds")))
                } else {
                    Ok(ValueRef::Null)
                }
            }
            Self::Bool(col) => {
                if row >= col.len() {
                    return Err(Error::Decode(format!("row index {row} out of bounds")));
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
            Self::Str(col) => {
                if row >= col.len() {
                    return Err(Error::Decode(format!("row index {row} out of bounds")));
                }
                Ok(col.get(row).map_or(ValueRef::Null, ValueRef::Str))
            }
            Self::Bytes(col) => {
                if row >= col.len() {
                    return Err(Error::Decode(format!("row index {row} out of bounds")));
                }
                Ok(col.get(row).map_or(ValueRef::Null, ValueRef::Bytes))
            }
            Self::Decimal { values, nulls } => read_prim!(values, nulls, Decimal),
            Self::Date { values, nulls } => read_prim!(values, nulls, Date),
            Self::Time { values, nulls } => read_prim!(values, nulls, Time),
            Self::DateTime { values, nulls } => read_prim!(values, nulls, DateTime),
            Self::Uuid { values, nulls } => read_prim!(values, nulls, Uuid),
            Self::Dynamic(col) => col.get_ref(row),
        }
    }
}

/// Lightweight, Arrow-free columnar batch trait exposed by columnar/chunked drivers.
pub trait ColumnBatch: Debug + Send + Sync {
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
    /// Returns [`Error::Decode`] if `index` is out of bounds or the column cannot be projected.
    fn column(&self, index: usize) -> Result<ColumnData<'_>>;
}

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
                None => Err(Error::Decode(format!("row {index} out of bounds"))),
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
}
