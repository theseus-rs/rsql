#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![cfg_attr(
    test,
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

#[cfg(feature = "format")]
#[macro_use]
extern crate rust_i18n;

mod chunk;
mod columnar;
mod connection;
mod driver;
mod driver_manager;
mod error;
mod metadata;
mod pool;
mod result;
mod row;
mod schema;
mod statement;
mod to_sql;
mod url;
mod value;

pub use chunk::{ChunkCursor, ChunkRowView, ColumnBuffer, ColumnChunk, MixedColumn};
pub use columnar::{
    BoolColumn, BytesColumn, ColumnBatch, ColumnData, DynamicBytesColumn, DynamicColumn,
    DynamicStrColumn, NullBuffer, StrColumn,
};
pub use connection::{
    BoxFuture, CachedMetadataConnection, Connection, ConnectionExt, DynConnection,
    DynConnectionRef, MockConnection, ScopedConnection, SqlTransaction, StatementMetadata,
    Transaction, TypedConnection, TypedConnectionExt, convert_to_at_placeholders,
    convert_to_numbered_placeholders,
};
#[cfg(feature = "sql-parse")]
pub use connection::{default_match_statement, is_read_only_sql};
pub use driver::{Driver, DynDriver, MockDriver, TypedDriver};
pub use driver_manager::DriverManager;
pub use error::{Error, Result};
pub use metadata::{Catalog, Column, ForeignKey, Index, Metadata, PrimaryKey, Schema, Table, View};
pub use pool::{DynPool, Pool, PoolConfig, PoolStats, PooledConnection};
pub use result::{
    BoxQueryResult, ChannelQueryResult, LimitQueryResult, MemoryQueryResult, QueryResult,
    QueryResultExt, SingleChunkQueryResult,
};
pub use row::{FromRow, FromValueRef, OwnedRow, Row, RowExt, SliceRow};
pub use schema::{ColumnInfo, DataType, ResultSchema};
pub use statement::{DEFAULT_STATEMENT_CACHE_CAPACITY, Statement, StatementCache};
pub use to_sql::{ParamRefs, ToSql, collect_params, to_values};
pub use url::UrlExtension;
#[cfg(feature = "format")]
pub use value::ValueFormatter;
pub use value::{ArrayRef, MapRef, Value, ValueRef, write_base64};

#[cfg(feature = "file-type")]
pub use file_type::FileType;
#[cfg(feature = "derive")]
pub use rsql_driver_macros::FromRow;

#[cfg(feature = "format")]
rust_i18n::i18n!("locales", fallback = "en");

#[cfg(all(test, feature = "derive"))]
mod derive_tests {
    use crate::{FromRow, OwnedRow, Result, ResultSchema, Row, Value};

    #[derive(Debug, PartialEq, FromRow)]
    #[rsql(crate = "crate")]
    struct OwnedUser {
        id: i64,
        #[rsql(rename = "full_name")]
        name: String,
        #[rsql(default)]
        nickname: String,
        #[rsql(skip)]
        computed: usize,
    }

    #[derive(Debug, PartialEq, FromRow)]
    #[rsql(crate = "crate")]
    struct BorrowedUser<'a> {
        #[rsql(column = 0)]
        id: i64,
        #[rsql(column = 1)]
        name: &'a str,
        #[rsql(column = 2)]
        note: Option<&'a str>,
    }

    #[derive(Debug, PartialEq, FromRow)]
    #[rsql(crate = "crate")]
    struct PairRow(i64, String);

    #[test]
    fn test_derive_from_row_owned_and_borrowed() -> Result<()> {
        let schema = ResultSchema::from_names(["id", "full_name", "note"]);
        let row = OwnedRow::new(
            schema,
            vec![
                Value::I64(7),
                Value::String("Alice".to_string()),
                Value::Null,
            ],
        );
        let dyn_row: &dyn Row = &row;

        let owned = OwnedUser::from_row(dyn_row)?;
        assert_eq!(
            owned,
            OwnedUser {
                id: 7,
                name: "Alice".to_string(),
                nickname: String::new(),
                computed: 0,
            }
        );

        let borrowed = BorrowedUser::from_row(dyn_row)?;
        assert_eq!(
            borrowed,
            BorrowedUser {
                id: 7,
                name: "Alice",
                note: None,
            }
        );

        let pair = PairRow::from_row(dyn_row)?;
        assert_eq!(pair, PairRow(7, "Alice".to_string()));

        // Missing column and type mismatch error cases
        let bad_schema = ResultSchema::from_names(["id"]);
        let bad_row = OwnedRow::new(bad_schema, vec![Value::String("not_int".to_string())]);
        let bad_dyn: &dyn Row = &bad_row;
        assert!(OwnedUser::from_row(bad_dyn).is_err());
        assert!(BorrowedUser::from_row(bad_dyn).is_err());
        assert!(PairRow::from_row(bad_dyn).is_err());
        Ok(())
    }
}
