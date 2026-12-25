use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

/// Logical SQL/driver data type for a result column.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum DataType {
    /// SQL `NULL` / untyped.
    Null,
    /// Boolean.
    Bool,
    /// Signed 8-bit integer.
    I8,
    /// Signed 16-bit integer.
    I16,
    /// Signed 32-bit integer.
    I32,
    /// Signed 64-bit integer.
    I64,
    /// Signed 128-bit integer.
    I128,
    /// Unsigned 8-bit integer.
    U8,
    /// Unsigned 16-bit integer.
    U16,
    /// Unsigned 32-bit integer.
    U32,
    /// Unsigned 64-bit integer.
    U64,
    /// Unsigned 128-bit integer.
    U128,
    /// 32-bit float.
    F32,
    /// 64-bit float.
    F64,
    /// UTF-8 string.
    Str,
    /// Binary bytes.
    Bytes,
    /// Fixed-point decimal.
    Decimal,
    /// Calendar date.
    Date,
    /// Wall-clock time.
    Time,
    /// Civil date and time.
    DateTime,
    /// UUID.
    Uuid,
    /// Array / list.
    Array,
    /// Map / struct / JSON object.
    Map,
    /// Unknown or driver-specific type.
    #[default]
    Unknown,
}

/// Metadata for a single column in a [`ResultSchema`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColumnInfo {
    name: String,
    data_type: DataType,
    native_type: String,
    nullable: Option<bool>,
}

impl ColumnInfo {
    /// Creates a new [`ColumnInfo`] with the given column name and unknown logical type.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            data_type: DataType::Unknown,
            native_type: String::new(),
            nullable: None,
        }
    }

    /// Creates a [`ColumnInfo`] with full type metadata.
    #[must_use]
    pub fn with_type(
        name: impl Into<String>,
        data_type: DataType,
        native_type: impl Into<String>,
        nullable: Option<bool>,
    ) -> Self {
        Self {
            name: name.into(),
            data_type,
            native_type: native_type.into(),
            nullable,
        }
    }

    /// Returns the column name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the logical [`DataType`].
    #[must_use]
    pub const fn data_type(&self) -> DataType {
        self.data_type
    }

    /// Returns the backend-native SQL type name (may be empty if unavailable).
    #[must_use]
    pub fn native_type(&self) -> &str {
        &self.native_type
    }

    /// Returns whether the column is nullable, if reported by the backend.
    #[must_use]
    pub const fn nullable(&self) -> Option<bool> {
        self.nullable
    }
}

/// Shared, immutable schema for a [`Statement`](crate::Statement), [`QueryResult`](crate::QueryResult),
/// [`ColumnBatch`](crate::ColumnBatch), or [`Row`](crate::Row).
///
/// Wrapped in `Arc<ResultSchema>` so column names and type metadata are never cloned during row
/// iteration and can be read concurrently with advancing the cursor.
#[derive(Clone, Debug)]
pub struct ResultSchema {
    columns: Box<[ColumnInfo]>,
    name_index: Option<HashMap<Box<str>, usize>>,
}

static EMPTY_SCHEMA: LazyLock<Arc<ResultSchema>> = LazyLock::new(|| {
    Arc::new(ResultSchema {
        columns: Box::new([]),
        name_index: None,
    })
});

impl ResultSchema {
    /// Threshold above which a hash index is constructed for O(1) column-name lookups.
    const HASH_THRESHOLD: usize = 8;

    /// Returns a shared empty [`ResultSchema`] without allocating.
    #[must_use]
    pub fn empty() -> Arc<Self> {
        Arc::clone(&EMPTY_SCHEMA)
    }

    /// Builds a shared [`ResultSchema`] from a list of [`ColumnInfo`] entries.
    #[must_use]
    pub fn new(columns: Vec<ColumnInfo>) -> Arc<Self> {
        if columns.is_empty() {
            return Self::empty();
        }
        let name_index = (columns.len() > Self::HASH_THRESHOLD).then(|| {
            let mut map = HashMap::with_capacity(columns.len());
            for (idx, col) in columns.iter().enumerate() {
                map.entry(col.name.as_str().into()).or_insert(idx);
            }
            map
        });
        Arc::new(Self {
            columns: columns.into_boxed_slice(),
            name_index,
        })
    }

    /// Builds a shared [`ResultSchema`] from column names only.
    #[must_use]
    pub fn from_names<I, S>(names: I) -> Arc<Self>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let columns: Vec<ColumnInfo> = names.into_iter().map(ColumnInfo::new).collect();
        Self::new(columns)
    }

    /// Returns the slice of column descriptors.
    #[must_use]
    pub fn columns(&self) -> &[ColumnInfo] {
        &self.columns
    }

    /// Returns an iterator over column names without allocating.
    pub fn column_names(
        &self,
    ) -> impl ExactSizeIterator<Item = &str> + DoubleEndedIterator + Clone {
        self.columns.iter().map(ColumnInfo::name)
    }

    /// Returns the number of columns.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.columns.len()
    }

    /// Returns `true` if there are no columns.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    /// Returns the column descriptor at `index`, if in bounds.
    #[must_use]
    pub fn column(&self, index: usize) -> Option<&ColumnInfo> {
        self.columns.get(index)
    }

    /// Finds the 0-based column ordinal matching `name` (exact match).
    #[must_use]
    pub fn index_of(&self, name: &str) -> Option<usize> {
        if let Some(map) = &self.name_index {
            map.get(name).copied()
        } else {
            self.columns.iter().position(|col| col.name == name)
        }
    }

    /// Finds the 0-based column ordinal matching `name` case-insensitively (ASCII).
    #[must_use]
    pub fn index_of_ignore_ascii_case(&self, name: &str) -> Option<usize> {
        if let Some(idx) = self.index_of(name) {
            return Some(idx);
        }
        self.columns
            .iter()
            .position(|col| col.name.eq_ignore_ascii_case(name))
    }
}

impl Default for ResultSchema {
    fn default() -> Self {
        Self {
            columns: Box::new([]),
            name_index: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_result_schema_small_and_large_lookup() {
        let small = ResultSchema::from_names(["id", "name", "score"]);
        assert_eq!(small.len(), 3);
        assert_eq!(small.index_of("id"), Some(0));
        assert_eq!(small.index_of("score"), Some(2));
        assert_eq!(small.index_of_ignore_ascii_case("NAME"), Some(1));
        assert_eq!(small.index_of("missing"), None);

        let names: Vec<String> = (0..16).map(|i| format!("col_{i}")).collect();
        let large = ResultSchema::from_names(names);
        assert_eq!(large.index_of("col_0"), Some(0));
        assert_eq!(large.index_of("col_15"), Some(15));
        assert_eq!(large.index_of("col_99"), None);
        assert_eq!(large.index_of_ignore_ascii_case("COL_15"), Some(15));
        assert_eq!(large.index_of_ignore_ascii_case("col_15"), Some(15));
        assert_eq!(large.index_of_ignore_ascii_case("MISSING"), None);
    }

    #[test]
    fn test_column_info_and_empty_schema() {
        assert_eq!(DataType::default(), DataType::Unknown);

        let basic = ColumnInfo::new("id");
        assert_eq!(basic.name(), "id");
        assert_eq!(basic.data_type(), DataType::Unknown);
        assert_eq!(basic.native_type(), "");
        assert_eq!(basic.nullable(), None);

        let typed = ColumnInfo::with_type("age", DataType::I32, "INT4", Some(false));
        assert_eq!(typed.name(), "age");
        assert_eq!(typed.data_type(), DataType::I32);
        assert_eq!(typed.native_type(), "INT4");
        assert_eq!(typed.nullable(), Some(false));

        let empty = ResultSchema::new(Vec::new());
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert!(empty.column(0).is_none());
        assert!(Arc::ptr_eq(&empty, &ResultSchema::empty()));

        let default_schema = ResultSchema::default();
        assert!(default_schema.is_empty());

        let schema = ResultSchema::new(vec![basic, typed]);
        assert!(!schema.is_empty());
        assert_eq!(schema.columns().len(), 2);
        assert_eq!(schema.column(1).map(ColumnInfo::name), Some("age"));
        assert!(schema.column(2).is_none());
        let names: Vec<&str> = schema.column_names().collect();
        assert_eq!(names, vec!["id", "age"]);
    }
}
