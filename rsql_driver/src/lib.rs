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
mod compression;
mod connection;
#[cfg(feature = "file-type")]
mod decompress;
mod driver;
mod driver_manager;
mod error;
mod metadata;
mod pool;
mod result;
mod row;
mod schema;
mod statement;
#[cfg(feature = "chrono")]
pub mod temporal;
mod to_sql;
mod url;
mod value;

pub use chunk::{ChunkCursor, ChunkRowView, ColumnBuffer, ColumnChunk, MixedColumn};
#[cfg(feature = "json")]
pub use columnar::JsonValueColumnReader;
pub use columnar::{
    BoolColumn, BoolReader, BytesColumn, BytesReader, ColumnBatch, ColumnData, ColumnReader,
    DynamicBytesColumn, DynamicColumn, DynamicStrColumn, F32Reader, F64Reader, FromBatch,
    FromColumn, GenericColumnReader, I32Reader, I64Reader, NullBuffer, OptColumnReader, StrColumn,
    StrReader, ValueColumnReader, ValueRefColumnReader,
};
#[cfg(all(feature = "file-type", not(target_family = "wasm")))]
pub use compression::sniff_file_type_async;
pub use compression::{
    DEFAULT_MAX_DECOMPRESSED_BYTES, MAX_DECOMPRESSION_DEPTH, copy_bounded, decompressed_file_name,
    is_windows_reserved_device_name, open_regular_file, parse_bounded_byte_limit,
    parse_max_decompressed_bytes, sanitize_temp_file_name, with_decompression_depth,
};
#[cfg(feature = "file-type")]
pub use compression::{MAX_FILE_TYPE_SNIFF_BYTES, sniff_file_type};
pub use connection::{
    BoxFuture, CachedMetadataConnection, Connection, ConnectionExt, DynConnection,
    DynConnectionRef, DynTransaction, MockConnection, ScopedConnection, SqlTransaction,
    StatementMetadata, Transaction, TransactionExt, TypedConnection, TypedConnectionExt,
    TypedSqlTransaction, TypedTransaction, TypedTransactionExt, convert_to_at_placeholders,
    convert_to_numbered_placeholders, validate_savepoint_name,
};
#[cfg(feature = "sql-parse")]
pub use connection::{default_match_statement, is_read_only_sql};
pub use driver::{Driver, DynDriver, MockDriver, TypedDriver};
pub use driver_manager::DriverManager;
pub use error::{Error, ErrorKind, Result};
pub use metadata::{Catalog, Column, ForeignKey, Index, Metadata, PrimaryKey, Schema, Table, View};
pub use pool::{DynPool, Pool, PoolConfig, PoolStats, PoolableConnection, PooledConnection};
pub use result::{
    BoxQueryResult, ChannelQueryResult, LimitQueryResult, MemoryQueryResult, MemoryRow,
    QueryResult, QueryResultExt, SingleChunkQueryResult, TypedQueryResult,
};
pub use row::{FromRow, FromSql, OwnedRow, Row, RowExt, SliceRow};
pub use schema::{ColumnInfo, DataType, ResultSchema};
pub use statement::{
    DEFAULT_STATEMENT_CACHE_CAPACITY, Statement, StatementCache, may_invalidate_schema,
};
pub use to_sql::{ParamRefs, Params, RawJson, ToSql, collect_params, to_values};
#[cfg(not(target_family = "wasm"))]
pub use url::resolve_and_validate_host;
pub use url::{
    UrlExtension, file_path_to_url, has_ambiguous_url_credentials, is_private_or_reserved_ip,
    is_sensitive_query_key, percent_decode, redact_url, resolve_and_validate_host_sync,
    validate_http_scheme,
};
#[cfg(feature = "format")]
pub use value::ValueFormatter;
pub use value::{
    Value, ValueRef, format_date, format_datetime, format_decimal, format_time,
    timestamp_to_utc_secs_and_nanos, write_base64, write_date, write_datetime, write_decimal,
    write_time,
};

#[cfg(feature = "file-type")]
pub use decompress::decompress_file;
#[cfg(feature = "file-type")]
pub use file_type::FileType;
#[cfg(feature = "derive")]
pub use rsql_driver_macros::{FromBatch, FromRow};

#[cfg(feature = "format")]
rust_i18n::i18n!("locales", fallback = "en");

#[cfg(all(test, feature = "derive"))]
mod derive_tests {
    use crate::{
        ColumnChunk, Error, FromBatch, FromRow, OwnedRow, Result, ResultSchema, Row, Value,
        ValueRef,
    };

    #[derive(Debug, PartialEq, FromRow, FromBatch)]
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

    #[derive(Debug, PartialEq, FromRow, FromBatch)]
    #[rsql(crate = "crate")]
    struct BorrowedUser<'a> {
        #[rsql(column = 0)]
        id: i64,
        #[rsql(column = 1)]
        name: &'a str,
        #[rsql(column = 2)]
        note: Option<&'a str>,
    }

    #[derive(Debug, PartialEq, FromRow, FromBatch)]
    #[rsql(crate = "crate")]
    struct PairRow(i64, String);

    #[test]
    fn test_derive_positional_defaults_and_unit_structs() -> Result<()> {
        #[derive(Debug, PartialEq, FromRow, FromBatch)]
        #[rsql(crate = "crate")]
        struct Defaults(#[rsql(default)] i64, #[rsql(default)] String);

        #[derive(Debug, PartialEq, FromRow, FromBatch)]
        #[rsql(crate = "crate")]
        struct Marker;

        let schema = ResultSchema::from_names(["id"]);
        let row = OwnedRow::new(std::sync::Arc::clone(&schema), vec![Value::Null]);
        assert_eq!(Defaults::from_row(&row)?, Defaults(0, String::new()));
        assert_eq!(Marker::from_row(&row)?, Marker);

        let mut chunk = ColumnChunk::with_capacity(schema, 2);
        chunk.push_cell(0, ValueRef::Null);
        chunk.finish_row();
        chunk.push_cell(0, ValueRef::I64(7));
        chunk.finish_row();
        let mut rows = Vec::new();
        Defaults::extend_from_batch(&chunk, &mut rows)?;
        assert_eq!(
            rows,
            [Defaults(0, String::new()), Defaults(7, String::new())]
        );
        let mut markers = Vec::new();
        Marker::extend_from_batch(&chunk, &mut markers)?;
        let mut visits = 0;
        let stopped = Marker::visit_batch(&chunk, |_| {
            visits += 1;
            Err(Error::query("stop"))
        });
        assert!(stopped.is_err());
        assert_eq!(visits, 1);
        assert!(Defaults::visit_batch(&chunk, |_| Err(Error::query("stop"))).is_err());
        let invalid = OwnedRow::new(ResultSchema::from_names(["id"]), vec![Value::Bool(true)]);
        assert!(Defaults::from_row(&invalid).is_err());
        assert_eq!(markers, [Marker, Marker]);
        Ok(())
    }

    #[test]
    fn test_derive_from_batch_owned_borrowed_and_tuple() -> Result<()> {
        let schema = ResultSchema::from_names(["id", "full_name", "note"]);
        let mut chunk = ColumnChunk::with_capacity(schema, 2);
        chunk.push_cell(0, ValueRef::I64(7));
        chunk.push_cell(1, ValueRef::Str("Alice"));
        chunk.push_cell(2, ValueRef::Null);
        chunk.finish_row();
        chunk.push_cell(0, ValueRef::I64(8));
        chunk.push_cell(1, ValueRef::Str("Bob"));
        chunk.push_cell(2, ValueRef::Str("vip"));
        chunk.finish_row();

        let mut owned = Vec::new();
        OwnedUser::extend_from_batch(&chunk, &mut owned)?;
        assert_eq!(
            owned,
            vec![
                OwnedUser {
                    id: 7,
                    name: "Alice".to_string(),
                    nickname: String::new(),
                    computed: 0,
                },
                OwnedUser {
                    id: 8,
                    name: "Bob".to_string(),
                    nickname: String::new(),
                    computed: 0,
                },
            ]
        );

        let mut borrowed = Vec::new();
        BorrowedUser::visit_batch(&chunk, |u| {
            borrowed.push(u);
            Ok(())
        })?;
        assert_eq!(
            borrowed,
            vec![
                BorrowedUser {
                    id: 7,
                    name: "Alice",
                    note: None,
                },
                BorrowedUser {
                    id: 8,
                    name: "Bob",
                    note: Some("vip"),
                },
            ]
        );

        let mut pairs = Vec::new();
        PairRow::extend_from_batch(&chunk, &mut pairs)?;
        let mut visited = Vec::new();
        PairRow::visit_batch(&chunk, |pair| {
            visited.push(pair);
            Ok(())
        })?;
        assert_eq!(visited, pairs);
        let mut decoded = Vec::new();
        BorrowedUser::extend_from_batch(&chunk, &mut decoded)?;
        assert_eq!(decoded, borrowed);
        assert!(PairRow::visit_batch(&chunk, |_| Err(Error::io("stop"))).is_err());
        assert!(BorrowedUser::visit_batch(&chunk, |_| Err(Error::io("stop"))).is_err());
        let invalid = ColumnChunk::with_capacity(ResultSchema::empty(), 1);
        assert!(BorrowedUser::extend_from_batch(&invalid, &mut decoded).is_err());
        assert!(PairRow::extend_from_batch(&invalid, &mut pairs).is_err());
        assert_eq!(
            pairs,
            vec![
                PairRow(7, "Alice".to_string()),
                PairRow(8, "Bob".to_string()),
            ]
        );
        Ok(())
    }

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

        // Concrete static decode AND dyn Row decode both work seamlessly.
        let owned_static = OwnedUser::from_row(&row)?;
        let owned = OwnedUser::from_row(dyn_row)?;
        assert_eq!(owned_static, owned);
        assert_eq!(
            owned,
            OwnedUser {
                id: 7,
                name: "Alice".to_string(),
                nickname: String::new(),
                computed: 0,
            }
        );

        let borrowed_static = BorrowedUser::from_row(&row)?;
        let borrowed = BorrowedUser::from_row(dyn_row)?;
        assert_eq!(borrowed_static, borrowed);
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

    #[cfg(feature = "json")]
    #[test]
    fn test_derive_from_batch_serde_json_null_semantics() -> Result<()> {
        #[derive(Debug, PartialEq, FromRow, FromBatch)]
        #[rsql(crate = "crate")]
        struct JsonDoc {
            doc: serde_json::Value,
            opt_doc: Option<serde_json::Value>,
        }

        let schema = ResultSchema::from_names(["doc", "opt_doc"]);
        let mut chunk = ColumnChunk::with_capacity(schema, 3);
        chunk.push_cell(0, ValueRef::Null);
        chunk.push_cell(1, ValueRef::Null);
        chunk.finish_row();
        chunk.push_cell(0, ValueRef::Json("null"));
        chunk.push_cell(1, ValueRef::Json("null"));
        chunk.finish_row();
        chunk.push_cell(0, ValueRef::Json(r#"{"k":1}"#));
        chunk.push_cell(1, ValueRef::Json(r#"{"k":2}"#));
        chunk.finish_row();

        let mut rows = Vec::new();
        JsonDoc::extend_from_batch(&chunk, &mut rows)?;
        assert_eq!(
            rows,
            vec![
                JsonDoc {
                    doc: serde_json::Value::Null,
                    opt_doc: None,
                },
                JsonDoc {
                    doc: serde_json::Value::Null,
                    opt_doc: Some(serde_json::Value::Null),
                },
                JsonDoc {
                    doc: serde_json::json!({"k": 1}),
                    opt_doc: Some(serde_json::json!({"k": 2})),
                },
            ]
        );
        Ok(())
    }
}

#[cfg(all(test, feature = "format"))]
#[test]
fn translations_support_namespaced_extensions_and_fallbacks() {
    static EXTENSION: std::sync::LazyLock<rust_i18n::SimpleBackend> =
        std::sync::LazyLock::new(|| {
            let mut backend = rust_i18n::SimpleBackend::new();
            backend.add_translations(
                "en".into(),
                std::collections::HashMap::from([("extra.test_message".into(), "Example".into())]),
            );
            backend
        });
    _rust_i18n_extend(&*EXTENSION, "extra");
    assert_eq!(_rust_i18n_translate("en-US", "test_message"), "Example");
    assert_eq!(_rust_i18n_translate("xx", "test_message"), "Example");
    assert!(_rust_i18n_try_translate("en", "list_delimiter").is_some());
    assert_eq!(_rust_i18n_translate("xx", "unknown_key"), "xx.unknown_key");
    assert!(
        _rust_i18n_available_locales()
            .iter()
            .any(|locale| locale == "en")
    );
}
