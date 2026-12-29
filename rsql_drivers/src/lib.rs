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
    BoolColumn, BoolReader, BoxFuture, BoxQueryResult, BytesColumn, BytesReader,
    CachedMetadataConnection, Catalog, ChannelQueryResult, ChunkCursor, ChunkRowView, Column,
    ColumnBatch, ColumnBuffer, ColumnChunk, ColumnData, ColumnInfo, ColumnReader, Connection,
    ConnectionExt, DataType, Driver, DynConnection, DynConnectionRef, DynDriver, DynPool, Error,
    ErrorKind, F32Reader, F64Reader, ForeignKey, FromBatch, FromColumn, FromRow, FromSql,
    GenericColumnReader, I32Reader, I64Reader, Index, JsonValueColumnReader, LimitQueryResult,
    MemoryQueryResult, MemoryRow, Metadata, MockConnection, MockDriver, NullBuffer,
    OptColumnReader, OwnedRow, ParamRefs, Params, Pool, PoolConfig, PoolStats, PooledConnection,
    PrimaryKey, QueryResult, QueryResultExt, Result, ResultSchema, Row, RowExt, Schema,
    ScopedConnection, SingleChunkQueryResult, SliceRow, SqlTransaction, Statement, StatementCache,
    StatementMetadata, StrColumn, StrReader, Table, ToSql, Transaction, TypedConnection,
    TypedConnectionExt, TypedDriver, TypedQueryResult, Value, ValueFormatter, ValueRef, View,
    collect_params, format_date, format_datetime, format_decimal, format_time, is_read_only_sql,
    write_base64, write_date, write_datetime, write_decimal, write_time,
};
