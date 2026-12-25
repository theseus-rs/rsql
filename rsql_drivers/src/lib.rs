#![cfg_attr(doc, doc = include_str!("../README.md"))]
#![cfg_attr(
    test,
    expect(
        clippy::panic_in_result_fn,
        reason = "test assertions intentionally panic when verification fails"
    )
)]

mod driver_manager;

pub use driver_manager::DriverManager;
pub use rsql_driver::{
    ArrayRef, BoolColumn, BoxFuture, BoxQueryResult, BytesColumn, CachedMetadataConnection,
    Catalog, ChannelQueryResult, ChunkCursor, ChunkRowView, Column, ColumnBatch, ColumnBuffer,
    ColumnChunk, ColumnData, ColumnInfo, Connection, ConnectionExt, DataType, Driver,
    DynConnection, DynConnectionRef, DynDriver, DynPool, Error, ForeignKey, FromRow, FromValueRef,
    Index, LimitQueryResult, MapRef, MemoryQueryResult, Metadata, MockConnection, MockDriver,
    NullBuffer, OwnedRow, ParamRefs, Pool, PoolConfig, PoolStats, PooledConnection, PrimaryKey,
    QueryResult, QueryResultExt, Result, ResultSchema, Row, RowExt, Schema, ScopedConnection,
    SingleChunkQueryResult, SliceRow, SqlTransaction, Statement, StatementCache, StatementMetadata,
    StrColumn, Table, ToSql, Transaction, TypedConnection, TypedConnectionExt, TypedDriver, Value,
    ValueFormatter, ValueRef, View, collect_params, is_read_only_sql, write_base64,
};
