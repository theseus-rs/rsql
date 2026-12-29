use crate::metadata;
use crate::results::{
    DuckDbArrowBatch, DuckDbQueryResult, build_arrow_result_schema, is_arrow_schema_supported,
    push_duckdb_row,
};
use file_type::FileType;
use rsql_driver::{
    ColumnChunk, DynConnectionRef, Error, Metadata, Result, ResultSchema, Statement,
    StatementMetadata, TypedConnection, TypedDriver, UrlExtension, ValueRef,
    default_match_statement,
};
use smallvec::SmallVec;
use sqlparser::ast::Statement as SqlStatement;
use sqlparser::dialect::{Dialect, DuckDbDialect};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;
use tokio::sync::{mpsc, oneshot};
use url::Url;

const FIRST_CHUNK_ROWS: usize = 128;
const FIRST_CHUNK_INITIAL_CAP: usize = 16;
const STREAM_CHUNK_ROWS: usize = 1024;
const STREAM_CHANNEL_BOUND: usize = 4;

type ParamVec = SmallVec<duckdb::types::Value, 8>;

enum QueryInit {
    Single(ColumnChunk),
    Stream {
        schema: Arc<ResultSchema>,
        initial: ColumnChunk,
        rx: mpsc::Receiver<Result<ColumnChunk>>,
    },
    ArrowSingle {
        schema: Arc<ResultSchema>,
        batch: Option<DuckDbArrowBatch>,
    },
    ArrowStream {
        schema: Arc<ResultSchema>,
        initial: DuckDbArrowBatch,
        rx: mpsc::Receiver<Result<DuckDbArrowBatch>>,
    },
}

enum WorkerCommand {
    Execute {
        sql: String,
        params: ParamVec,
        reply: oneshot::Sender<Result<u64>>,
    },
    ExecuteBatch {
        sql: String,
        reply: oneshot::Sender<Result<u64>>,
    },
    Prepare {
        sql: String,
        reply: oneshot::Sender<Result<()>>,
    },
    Query {
        sql: String,
        params: ParamVec,
        reply: oneshot::Sender<Result<QueryInit>>,
    },
    Reset {
        reply: oneshot::Sender<Result<()>>,
    },
    IsHealthy {
        reply: oneshot::Sender<bool>,
    },
    Close {
        reply: oneshot::Sender<Result<()>>,
    },
}

#[derive(Debug)]
pub struct Driver;

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "duckdb"
    }

    fn connect(&self, url: &str) -> impl Future<Output = Result<Self::Connection>> + Send {
        std::future::ready(Connection::new(url))
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type.extensions().contains(&"duckdb")
    }
}

rsql_driver::impl_dyn_driver!(Driver);

pub struct Connection {
    url: String,
    cmd_tx: Option<std_mpsc::Sender<WorkerCommand>>,
    worker: Option<JoinHandle<()>>,
    dirty: bool,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("url", &self.url)
            .field("open", &self.cmd_tx.is_some())
            .finish_non_exhaustive()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        drop(self.cmd_tx.take());
        if let Some(handle) = self.worker.take() {
            drop(handle.join());
        }
    }
}

impl Connection {
    pub(crate) fn new(url: &str) -> Result<Self> {
        let parsed_url = Url::parse(url)?;
        let file_path = parsed_url.to_file().ok();

        let (cmd_tx, cmd_rx) = std_mpsc::channel::<WorkerCommand>();
        let (init_tx, init_rx) = std_mpsc::sync_channel::<Result<()>>(1);

        let worker = std::thread::Builder::new()
            .name("rsql-duckdb".to_string())
            .spawn(move || run_worker(file_path, &init_tx, &cmd_rx))
            .map_err(|error| Error::connection(error.to_string()))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                url: url.to_string(),
                cmd_tx: Some(cmd_tx),
                worker: Some(worker),
                dirty: false,
            }),
            Ok(Err(err)) => {
                drop(worker.join());
                Err(err)
            }
            Err(_) => {
                drop(worker.join());
                Err(Error::connection(
                    "DuckDB worker thread terminated during startup",
                ))
            }
        }
    }

    fn send_cmd(&self, cmd: WorkerCommand) -> Result<()> {
        let tx = self
            .cmd_tx
            .as_ref()
            .ok_or_else(|| Error::connection("DuckDB connection is closed"))?;
        tx.send(cmd)
            .map_err(|_err| Error::connection("DuckDB worker thread terminated"))
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = DuckDbQueryResult<'c>;

    fn url(&self) -> &str {
        &self.url
    }

    async fn execute_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        'c: 'p,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(WorkerCommand::Execute {
            sql: sql.to_string(),
            params: to_duckdb_params(params),
            reply: reply_tx,
        })?;
        reply_rx
            .await
            .map_err(|_err| Error::connection("DuckDB worker dropped execute response"))?
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(WorkerCommand::Query {
            sql: sql.to_string(),
            params: to_duckdb_params(params),
            reply: reply_tx,
        })?;
        let init = reply_rx
            .await
            .map_err(|_err| Error::connection("DuckDB worker dropped query response"))??;
        Ok(match init {
            QueryInit::Single(chunk) => DuckDbQueryResult::single(chunk),
            QueryInit::Stream {
                schema,
                initial,
                rx,
            } => DuckDbQueryResult::streaming(schema, initial, rx),
            QueryInit::ArrowSingle { schema, batch } => {
                DuckDbQueryResult::arrow_single(schema, batch)
            }
            QueryInit::ArrowStream {
                schema,
                initial,
                rx,
            } => DuckDbQueryResult::arrow_stream(schema, initial, rx),
        })
    }

    async fn prepare<'c, 'p>(&'c mut self, sql: &'p str) -> Result<Statement>
    where
        'c: 'p,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(WorkerCommand::Prepare {
            sql: sql.to_string(),
            reply: reply_tx,
        })?;
        reply_rx
            .await
            .map_err(|_err| Error::connection("DuckDB worker dropped prepare response"))??;
        // DuckDB only populates column metadata after statement execution.
        Ok(Statement::new(sql, ResultSchema::empty()))
    }

    async fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        'c: 'p,
    {
        self.execute_refs(stmt.effective_sql(), params).await
    }

    async fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        self.query_refs(stmt.effective_sql(), params).await
    }

    async fn execute_batch<'c, 'p>(&'c mut self, sql: &'p str) -> Result<u64>
    where
        'c: 'p,
    {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(WorkerCommand::ExecuteBatch {
            sql: sql.to_string(),
            reply: reply_tx,
        })?;
        reply_rx
            .await
            .map_err(|_err| Error::connection("DuckDB worker dropped batch response"))?
    }

    fn is_dirty(&self) -> bool {
        self.dirty
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    async fn reset(&mut self) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(WorkerCommand::Reset { reply: reply_tx })?;
        reply_rx
            .await
            .map_err(|_err| Error::connection("DuckDB worker dropped reset response"))??;
        self.dirty = false;
        Ok(())
    }

    async fn close(&mut self) -> Result<()> {
        if let Some(tx) = self.cmd_tx.take() {
            let (reply_tx, reply_rx) = oneshot::channel();
            if tx.send(WorkerCommand::Close { reply: reply_tx }).is_ok() {
                let res = reply_rx
                    .await
                    .map_err(|_err| Error::connection("DuckDB worker dropped close response"))?;
                if let Some(handle) = self.worker.take() {
                    drop(handle.join());
                }
                return res;
            }
        }
        if let Some(handle) = self.worker.take() {
            drop(handle.join());
        }
        Ok(())
    }

    async fn is_healthy(&mut self) -> bool {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .send_cmd(WorkerCommand::IsHealthy { reply: reply_tx })
            .is_err()
        {
            return false;
        }
        reply_rx.await.unwrap_or(false)
    }

    async fn metadata(&mut self) -> Result<Arc<Metadata>> {
        let metadata = metadata::get_metadata(&mut DynConnectionRef(self)).await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(DuckDbDialect {})
    }

    fn match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        let default = default_match_statement(statement);
        match default {
            StatementMetadata::Unknown => match statement {
                SqlStatement::Install { .. }
                | SqlStatement::AttachDuckDBDatabase { .. }
                | SqlStatement::CreateMacro { .. }
                | SqlStatement::CreateSecret { .. }
                | SqlStatement::DetachDuckDBDatabase { .. }
                | SqlStatement::Load { .. } => StatementMetadata::DDL,
                _ => StatementMetadata::Unknown,
            },
            other => other,
        }
    }
}

fn run_worker(
    file_path: Option<PathBuf>,
    init_tx: &std_mpsc::SyncSender<Result<()>>,
    cmd_rx: &std_mpsc::Receiver<WorkerCommand>,
) {
    let conn = match file_path {
        Some(path) => duckdb::Connection::open(path),
        None => duckdb::Connection::open_in_memory(),
    };
    let conn = match conn {
        Ok(conn) => {
            if init_tx.send(Ok(())).is_err() {
                return;
            }
            conn
        }
        Err(err) => {
            drop(init_tx.send(Err(Error::connection(err.to_string()))));
            return;
        }
    };

    let mut scratch = String::new();
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            WorkerCommand::Execute { sql, params, reply } => {
                let res = conn
                    .execute(&sql, duckdb::params_from_iter(params.iter()))
                    .map(|rows| rows as u64)
                    .map_err(map_duckdb_error);
                drop(reply.send(res));
            }
            WorkerCommand::ExecuteBatch { sql, reply } => {
                let res = conn
                    .execute_batch(&sql)
                    .map(|()| 0)
                    .map_err(map_duckdb_error);
                drop(reply.send(res));
            }
            WorkerCommand::Prepare { sql, reply } => {
                let res = conn.prepare(&sql).map(|_stmt| ()).map_err(map_duckdb_error);
                drop(reply.send(res));
            }
            WorkerCommand::Query { sql, params, reply } => {
                handle_query(&conn, &sql, &params, &mut scratch, reply);
            }
            WorkerCommand::Reset { reply } => {
                // Best-effort rollback if a transaction was left open, then verify liveness.
                drop(conn.execute_batch("ROLLBACK"));
                let res = conn
                    .query_row("SELECT 1", [], |_| Ok(()))
                    .map_err(map_duckdb_error);
                drop(reply.send(res));
            }
            WorkerCommand::IsHealthy { reply } => {
                let ok = conn.query_row("SELECT 1", [], |_| Ok(())).is_ok();
                if reply.send(ok).is_err() {}
            }
            WorkerCommand::Close { reply } => {
                let res = conn.close().map_err(|(_conn, err)| map_duckdb_error(err));
                drop(reply.send(res));
                return;
            }
        }
    }
}

fn handle_query(
    conn: &duckdb::Connection,
    sql: &str,
    params: &ParamVec,
    scratch: &mut String,
    reply: oneshot::Sender<Result<QueryInit>>,
) {
    let mut stmt = match conn.prepare(sql) {
        Ok(stmt) => stmt,
        Err(err) => {
            drop(reply.send(Err(map_duckdb_error(err))));
            return;
        }
    };

    // Fast path: true C++ streaming via DuckDB `stream_arrow` (never materializes the full result
    // set in DuckDB RAM, yields zero-copy 2048-row Arrow batches, and cancels immediately on drop).
    if let Ok(mut stream) = stmt.stream_arrow(duckdb::params_from_iter(params.iter())) {
        let arrow_schema = stream.get_schema();
        if is_arrow_schema_supported(&arrow_schema) {
            let schema = build_arrow_result_schema(&arrow_schema);
            let first = match stream.next() {
                None => {
                    drop(reply.send(Ok(QueryInit::ArrowSingle {
                        schema,
                        batch: None,
                    })));
                    return;
                }
                Some(Err(err)) => {
                    drop(reply.send(Err(map_duckdb_error(err))));
                    return;
                }
                Some(Ok(rb)) => match DuckDbArrowBatch::from_record_batch(Arc::clone(&schema), &rb)
                {
                    Ok(batch) => batch,
                    Err(err) => {
                        drop(reply.send(Err(err)));
                        return;
                    }
                },
            };

            let second = match stream.next() {
                None => {
                    drop(reply.send(Ok(QueryInit::ArrowSingle {
                        schema,
                        batch: Some(first),
                    })));
                    return;
                }
                Some(Err(err)) => {
                    drop(reply.send(Err(map_duckdb_error(err))));
                    return;
                }
                Some(Ok(rb)) => match DuckDbArrowBatch::from_record_batch(Arc::clone(&schema), &rb)
                {
                    Ok(batch) => batch,
                    Err(err) => {
                        drop(reply.send(Err(err)));
                        return;
                    }
                },
            };

            let (tx, rx) = mpsc::channel(STREAM_CHANNEL_BOUND);
            if reply
                .send(Ok(QueryInit::ArrowStream {
                    schema: Arc::clone(&schema),
                    initial: first,
                    rx,
                }))
                .is_err()
            {
                return;
            }
            if tx.blocking_send(Ok(second)).is_err() {
                return;
            }
            for next in stream {
                let item = match next {
                    Ok(rb) => DuckDbArrowBatch::from_record_batch(Arc::clone(&schema), &rb),
                    Err(err) => Err(map_duckdb_error(err)),
                };
                if tx.blocking_send(item).is_err() {
                    return;
                }
            }
            return;
        }
    }

    handle_query_rows_fallback(&mut stmt, params, scratch, reply);
}

fn handle_query_rows_fallback(
    stmt: &mut duckdb::Statement<'_>,
    params: &ParamVec,
    scratch: &mut String,
    reply: oneshot::Sender<Result<QueryInit>>,
) {
    let mut rows = match stmt.query(duckdb::params_from_iter(params.iter())) {
        Ok(rows) => rows,
        Err(err) => {
            drop(reply.send(Err(map_duckdb_error(err))));
            return;
        }
    };
    let Some(columns) = rows.as_ref().map(duckdb::Statement::column_names) else {
        drop(reply.send(Err(Error::io("DuckDB query did not return row metadata"))));
        return;
    };
    let schema = ResultSchema::from_names(columns);

    let mut first_chunk = ColumnChunk::with_capacity(Arc::clone(&schema), FIRST_CHUNK_INITIAL_CAP);
    let mut overflow_chunk: Option<ColumnChunk> = None;

    loop {
        match rows.next() {
            Ok(Some(row)) => {
                if first_chunk.row_count() < FIRST_CHUNK_ROWS {
                    if let Err(err) = push_duckdb_row(row, &schema, &mut first_chunk, scratch) {
                        drop(reply.send(Err(err)));
                        return;
                    }
                } else {
                    let mut next_chunk =
                        ColumnChunk::with_capacity(Arc::clone(&schema), STREAM_CHUNK_ROWS);
                    if let Err(err) = push_duckdb_row(row, &schema, &mut next_chunk, scratch) {
                        drop(reply.send(Err(err)));
                        return;
                    }
                    overflow_chunk = Some(next_chunk);
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                drop(reply.send(Err(map_duckdb_error(err))));
                return;
            }
        }
    }

    let Some(mut chunk) = overflow_chunk else {
        drop(reply.send(Ok(QueryInit::Single(first_chunk))));
        return;
    };

    let (tx, rx) = mpsc::channel(STREAM_CHANNEL_BOUND);
    if reply
        .send(Ok(QueryInit::Stream {
            schema: Arc::clone(&schema),
            initial: first_chunk,
            rx,
        }))
        .is_err()
    {
        return;
    }

    loop {
        match rows.next() {
            Ok(Some(row)) => {
                if let Err(err) = push_duckdb_row(row, &schema, &mut chunk, scratch) {
                    drop(tx.blocking_send(Err(err)));
                    return;
                }
                if chunk.row_count() >= STREAM_CHUNK_ROWS {
                    let full = std::mem::replace(
                        &mut chunk,
                        ColumnChunk::with_capacity(Arc::clone(&schema), STREAM_CHUNK_ROWS),
                    );
                    if tx.blocking_send(Ok(full)).is_err() {
                        return;
                    }
                }
            }
            Ok(None) => {
                if chunk.row_count() > 0 {
                    drop(tx.blocking_send(Ok(chunk)));
                }
                return;
            }
            Err(err) => {
                drop(tx.blocking_send(Err(map_duckdb_error(err))));
                return;
            }
        }
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used ergonomically as map_err(map_duckdb_error)"
)]
pub(crate) fn map_duckdb_error(error: duckdb::Error) -> Error {
    match &error {
        duckdb::Error::DuckDBFailure(_, _) => Error::query(error.to_string()),
        _ => Error::io(error.to_string()),
    }
}

fn to_duckdb_params(params: &[ValueRef<'_>]) -> ParamVec {
    let mut out = ParamVec::with_capacity(params.len());
    for value in params {
        let converted = match value {
            ValueRef::Null => duckdb::types::Value::Null,
            ValueRef::Bool(v) => duckdb::types::Value::Boolean(*v),
            ValueRef::I8(v) => duckdb::types::Value::TinyInt(*v),
            ValueRef::I16(v) => duckdb::types::Value::SmallInt(*v),
            ValueRef::I32(v) => duckdb::types::Value::Int(*v),
            ValueRef::I64(v) => duckdb::types::Value::BigInt(*v),
            ValueRef::I128(v) => duckdb::types::Value::HugeInt(*v),
            ValueRef::U8(v) => duckdb::types::Value::UTinyInt(*v),
            ValueRef::U16(v) => duckdb::types::Value::USmallInt(*v),
            ValueRef::U32(v) => duckdb::types::Value::UInt(*v),
            ValueRef::U64(v) => duckdb::types::Value::UBigInt(*v),
            ValueRef::F32(v) => duckdb::types::Value::Float(*v),
            ValueRef::F64(v) => duckdb::types::Value::Double(*v),
            ValueRef::Str(v) | ValueRef::Json(v) => duckdb::types::Value::Text((*v).to_string()),
            ValueRef::Bytes(v) => duckdb::types::Value::Blob((*v).to_vec()),
            other => duckdb::types::Value::Text(other.to_string()),
        };
        out.push(converted);
    }
    out
}

#[cfg(test)]
mod test {
    use super::{
        DuckDbQueryResult, FileType, ParamVec, QueryInit, ValueRef, handle_query_rows_fallback,
        map_duckdb_error, oneshot, to_duckdb_params,
    };
    use crate::Driver;
    use indoc::indoc;
    use jiff::civil::DateTime;
    use rsql_driver::{
        ConnectionExt, Driver as _, ErrorKind, LimitQueryResult, QueryResult, QueryResultExt,
        Result, RowExt, StatementMetadata, TypedConnection, TypedConnectionExt, Value,
    };
    use rsql_driver_test_utils::dataset_url;

    const DATABASE_URL: &str = "duckdb://";

    #[tokio::test]
    async fn test_driver_connect() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;
        assert_eq!(DATABASE_URL, connection.url());
        assert!(connection.is_healthy().await);
        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_connection_interface() -> Result<()> {
        let database_url = dataset_url("duckdb", "users.duckdb");
        let driver = Driver;
        let mut connection = driver.connect(&database_url).await?;

        let mut query_result = connection
            .query("SELECT id, name FROM users ORDER BY id", ())
            .await?;

        assert_eq!(
            query_result.schema().column_names().collect::<Vec<_>>(),
            vec!["id", "name"]
        );
        let row = query_result.next().await?.expect("row 1");
        assert_eq!(
            row.to_owned_values()?,
            vec![Value::I64(1), Value::String("John Doe".to_string())]
        );
        let row = query_result.next().await?.expect("row 2");
        assert_eq!(
            row.to_owned_values()?,
            vec![Value::I64(2), Value::String("Jane Smith".to_string())]
        );
        assert!(query_result.next().await?.is_none());
        drop(query_result);

        connection.close().await?;
        Ok(())
    }

    /// Reference: <https://duckdb.org/docs/sql/data_types/overview.html>
    #[tokio::test]
    async fn test_table_data_types() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;
        let sql = indoc! {r"
            CREATE TABLE data_types (
                varchar_type VARCHAR,
                blob_type BLOB,
                bool_type BOOL,
                bit_type BIT,
                tinyint_type TINYINT,
                smallint_type SMALLINT,
                integer_type INTEGER,
                bigint_type BIGINT,
                utinyint_type UTINYINT,
                usmallint_type USMALLINT,
                uinteger_type UINTEGER,
                ubigint_type UBIGINT,
                real_type REAL,
                double_type DOUBLE,
                decimal_type DECIMAL(5,2),
                date_type DATE,
                time_type TIME,
                timestamp_type TIMESTAMP
            )
        "};
        let _ = connection.execute(sql, ()).await?;

        let sql = indoc! {r"
            INSERT INTO data_types (
                varchar_type, blob_type, bool_type, bit_type,
                tinyint_type, smallint_type, integer_type, bigint_type,
                utinyint_type, usmallint_type, uinteger_type, ubigint_type,
                real_type, double_type, decimal_type,
                date_type, time_type, timestamp_type
            ) VALUES (
                 'a', 'foo', true, '101010',
                 127, 32767, 2147483647, 9223372036854775807,
                 255, 65535, 4294967295, 18446744073709551615,
                 123.45, 123.0, 123.0,
                 '2022-01-01', '14:30:00', '2022-01-01 14:30:00'
            )
        "};
        let _ = connection.execute(sql, ()).await?;

        let sql = indoc! {r"
            SELECT varchar_type, blob_type, bool_type, bit_type,
                   tinyint_type, smallint_type, integer_type, bigint_type,
                   utinyint_type, usmallint_type, uinteger_type, ubigint_type,
                   real_type, double_type, decimal_type,
                   date_type, time_type, timestamp_type
              FROM data_types
        "};
        let mut query_result = connection.query(sql, ()).await?;

        if let Some(row) = query_result.next().await? {
            assert_eq!(row.get_ref(0)?.into_owned(), Value::String("a".to_string()));
            assert_eq!(row.get_ref(1)?.into_owned(), Value::Bytes(b"foo".to_vec()));
            assert_eq!(row.get_ref(2)?.into_owned(), Value::Bool(true));
            assert_eq!(row.get_ref(3)?.into_owned(), Value::Bytes(vec![2, 234]));
            assert_eq!(row.get_ref(4)?.into_owned(), Value::I8(127));
            assert_eq!(row.get_ref(5)?.into_owned(), Value::I16(32_767));
            assert_eq!(row.get_ref(6)?.into_owned(), Value::I32(2_147_483_647));
            assert_eq!(
                row.get_ref(7)?.into_owned(),
                Value::I64(9_223_372_036_854_775_807)
            );
            assert_eq!(row.get_ref(8)?.into_owned(), Value::U8(255));
            assert_eq!(row.get_ref(9)?.into_owned(), Value::U16(65_535));
            assert_eq!(row.get_ref(10)?.into_owned(), Value::U32(4_294_967_295));
            assert_eq!(
                row.get_ref(11)?.into_owned(),
                Value::U64(18_446_744_073_709_551_615)
            );
            assert_eq!(row.get_ref(12)?.into_owned(), Value::F32(123.45));
            assert_eq!(row.get_ref(13)?.into_owned(), Value::F64(123.0));
            assert_eq!(
                row.get_ref(14)?.into_owned(),
                Value::String("123.00".to_string())
            );
            let date = jiff::civil::date(2022, 1, 1);
            assert_eq!(row.get_ref(15)?.into_owned(), Value::Date(date));
            let time = jiff::civil::time(14, 30, 0, 0);
            assert_eq!(row.get_ref(16)?.into_owned(), Value::Time(time));
            let date_time = DateTime::from_parts(date, time);
            assert_eq!(row.get_ref(17)?.into_owned(), Value::DateTime(date_time));
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_dialect() -> Result<()> {
        let driver = Driver;
        let connection = driver.connect(DATABASE_URL).await?;
        let dialect = connection.dialect();

        assert!(dialect.is_delimited_identifier_start('"'));
        assert!(!dialect.is_delimited_identifier_start('\''));
        assert!(dialect.is_identifier_start('a'));
        assert!(dialect.is_identifier_part('_'));

        Ok(())
    }

    #[tokio::test]
    async fn test_parse_sql() -> Result<()> {
        let driver = Driver;
        let connection = driver.connect(DATABASE_URL).await?;

        let ddl_sql_statements = [
            "INSTALL extension_name",
            "ATTACH 'file.db'",
            "CREATE MACRO add(a, b) AS a + b",
            "CREATE SECRET secret_name ( TYPE secret_type )",
            "DETACH file",
            "LOAD extension_name",
        ];

        for sql in ddl_sql_statements {
            let statement_meta = connection.parse_sql(sql);
            assert!(matches!(statement_meta, StatementMetadata::DDL));
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_with_params() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute(
                "CREATE TABLE test_params (id INTEGER, name VARCHAR, score DOUBLE)",
                (),
            )
            .await?;

        let rows = connection
            .execute(
                "INSERT INTO test_params (id, name, score) VALUES (?, ?, ?)",
                (1i32, "Alice", 95.5f64),
            )
            .await?;
        assert_eq!(rows, 1);

        let mut query_result = connection
            .query(
                "SELECT id, name, score FROM test_params WHERE id = ?",
                (1i32,),
            )
            .await?;

        let row = query_result.next().await?.expect("row");
        assert_eq!(
            row.to_owned_values()?,
            vec![
                Value::I32(1),
                Value::String("Alice".to_string()),
                Value::F64(95.5),
            ]
        );
        assert!(query_result.next().await?.is_none());
        drop(query_result);

        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_streaming_and_early_limit_cancellation() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let sql = "SELECT range AS id, 'label_' || range AS label FROM range(1, 3001)";
        let mut result = connection.query(sql, ()).await?;
        let mut count = 0usize;
        let mut last_id = 0i64;
        while let Some(row) = result.next().await? {
            last_id = row.get::<i64>(0)?;
            let label = row.get::<&str>(1)?;
            assert!(label.starts_with("label_"));
            count += 1;
        }
        assert_eq!(count, 3000);
        assert_eq!(last_id, 3000);
        drop(result);

        let result = connection.query(sql, ()).await?;
        let mut limited = LimitQueryResult::new(result, 50);
        let mut limited_count = 0usize;
        while limited.next().await?.is_some() {
            limited_count += 1;
        }
        assert_eq!(limited_count, 50);
        assert!(limited.truncated());
        drop(limited);

        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_driver_metadata_debug_errors_and_lifecycle() -> Result<()> {
        let driver = Driver;
        let plain_text = FileType::from_bytes(b"hello world");
        assert_eq!(rsql_driver::TypedDriver::identifier(&driver), "duckdb");
        assert_eq!(rsql_driver::Driver::identifier(&driver), "duckdb");
        assert!(!rsql_driver::TypedDriver::supports_file_type(
            &driver, plain_text
        ));
        assert!(!rsql_driver::Driver::supports_file_type(
            &driver, plain_text
        ));

        // Invalid URL & invalid path (triggers worker startup Err)
        assert!(driver.connect("not a url").await.is_err());
        assert!(
            driver
                .connect("duckdb:///nonexistent_dir_xyz_99999/test.duckdb")
                .await
                .is_err()
        );

        let mut connection = rsql_driver::TypedDriver::connect(&driver, DATABASE_URL).await?;
        assert!(format!("{connection:?}").contains("duckdb://"));
        assert!(connection.is_healthy().await);

        // Prepare, execute_prepared_refs, query_prepared_refs, execute_batch
        let batch_rows = connection
            .execute_batch(
                "CREATE TABLE items (id INTEGER, label VARCHAR); \
                 INSERT INTO items VALUES (1, 'one'), (2, 'two');",
            )
            .await?;
        assert_eq!(batch_rows, 0);
        assert!(connection.execute_batch("INVALID SQL;").await.is_err());

        let ins_stmt = connection
            .prepare("INSERT INTO items VALUES (?, ?)")
            .await?;
        let inserted = connection
            .execute_prepared_refs(&ins_stmt, &[ValueRef::I32(3), ValueRef::Str("three")])
            .await?;
        assert_eq!(inserted, 1);

        let sel_stmt = connection
            .prepare("SELECT label FROM items WHERE id = ?")
            .await?;
        let mut res = connection
            .query_prepared_refs(&sel_stmt, &[ValueRef::I32(3)])
            .await?;
        let row = res.next().await?.expect("row");
        assert_eq!(row.get::<&str>(0)?, "three");
        drop(res);

        // Error paths: invalid prepare, execute, query, runtime cast error
        assert!(connection.prepare("SELECT FROM").await.is_err());
        assert!(connection.execute("SELECT FROM", ()).await.is_err());
        assert!(connection.query("SELECT FROM", ()).await.is_err());
        assert!(
            connection
                .query("SELECT CAST('not_a_number' AS INTEGER)", ())
                .await
                .is_err()
        );

        // Empty result (ArrowSingle { batch: None })
        let mut empty = connection.query("SELECT 1 WHERE false", ()).await?;
        assert!(empty.next().await?.is_none());
        assert!(empty.next_batch().await?.is_none());
        drop(empty);

        // Match statement non-Unknown and Unknown fallback
        assert!(matches!(
            connection.parse_sql("SELECT 1"),
            StatementMetadata::Query
        ));
        assert!(matches!(
            connection.parse_sql("EXPLAIN SELECT 1"),
            StatementMetadata::Unknown
        ));

        // Close, double-close, and operations after close
        connection.close().await?;
        assert!(!connection.is_healthy().await);
        assert!(connection.execute("SELECT 1", ()).await.is_err());
        assert!(connection.query("SELECT 1", ()).await.is_err());
        assert!(connection.prepare("SELECT 1").await.is_err());
        assert!(connection.execute_batch("SELECT 1").await.is_err());
        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_arrow_batch_streaming_and_all_param_types() -> Result<()> {
        let driver = Driver;
        let mut connection = rsql_driver::TypedDriver::connect(&driver, DATABASE_URL).await?;

        // Multi-batch ArrowStream via next_batch()
        let mut res = connection
            .query("SELECT range AS id FROM range(0, 5000)", ())
            .await?;
        let mut batches = 0usize;
        let mut rows = 0usize;
        while let Some(batch) = res.next_batch().await? {
            batches += 1;
            rows += batch.num_rows();
        }
        assert!(batches >= 2);
        assert_eq!(rows, 5000);
        drop(res);

        // Early drop during ArrowStream
        let mut early = connection
            .query("SELECT range AS id FROM range(0, 50000)", ())
            .await?;
        assert!(early.next_batch().await?.is_some());
        drop(early);

        // Runtime errors on 2nd Arrow batch and 3rd+ Arrow batch (single-threaded for deterministic order)
        let _ = connection.execute("SET threads = 1", ()).await?;
        assert!(
            connection
                .query(
                    "SELECT CAST(CASE WHEN range = 2500 THEN 'x' ELSE CAST(range AS VARCHAR) END AS INTEGER) \
                     FROM range(0, 3000)",
                    ()
                )
                .await
                .is_err()
        );
        if let Ok(mut late_err_res) = connection
            .query(
                "SELECT CAST(CASE WHEN range = 50000 THEN 'x' ELSE CAST(range AS VARCHAR) END AS INTEGER) \
                 FROM range(0, 60000)",
                (),
            )
            .await
        {
            let mut saw_late_err = false;
            loop {
                match late_err_res.next_batch().await {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        saw_late_err = true;
                        break;
                    }
                }
            }
            assert!(saw_late_err);
        }

        // Natural fallback for unsupported Arrow types (LIST / STRUCT / MAP)
        assert!(connection.query("SELECT [1, 2, 3]", ()).await.is_err());
        assert!(connection.query("SELECT {'a': 1}", ()).await.is_err());
        assert!(connection.query("SELECT MAP {'k': 'v'}", ()).await.is_err());

        // Exercise to_duckdb_params for every ValueRef variant
        let date = jiff::civil::date(2024, 5, 6);
        let time = jiff::civil::time(10, 20, 30, 0);
        let dt = DateTime::from_parts(date, time);
        let params_in = [
            ValueRef::Null,
            ValueRef::Bool(true),
            ValueRef::I8(-1),
            ValueRef::I16(-2),
            ValueRef::I32(-3),
            ValueRef::I64(-4),
            ValueRef::I128(-5),
            ValueRef::U8(6),
            ValueRef::U16(7),
            ValueRef::U32(8),
            ValueRef::U64(9),
            ValueRef::F32(1.5),
            ValueRef::F64(2.5),
            ValueRef::Str("hi"),
            ValueRef::Bytes(b"bin"),
            ValueRef::Date(date),
            ValueRef::Time(time),
            ValueRef::DateTime(dt),
        ];
        let converted = to_duckdb_params(&params_in);
        assert_eq!(converted.len(), params_in.len());

        // map_duckdb_error both branches
        let non_failure = map_duckdb_error(duckdb::Error::QueryReturnedNoRows);
        assert!(matches!(non_failure.kind(), ErrorKind::IoError(_)));

        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_handle_query_rows_fallback_single_and_stream() {
        let conn = duckdb::Connection::open_in_memory().expect("open");
        let mut scratch = String::new();
        let empty_params = ParamVec::new();

        // Single chunk fallback (< FIRST_CHUNK_ROWS)
        let mut stmt = conn
            .prepare("SELECT range AS id, 'row_' || range AS lbl FROM range(0, 5)")
            .expect("prep");
        let (tx, rx) = oneshot::channel();
        handle_query_rows_fallback(&mut stmt, &empty_params, &mut scratch, tx);
        let init = rx.await.expect("recv").expect("init");
        let QueryInit::Single(chunk) = init else {
            panic!("expected Single");
        };
        let mut single_res = DuckDbQueryResult::single(chunk);
        let mut count = 0usize;
        while single_res.next().await.expect("next").is_some() {
            count += 1;
        }
        assert_eq!(count, 5);

        // Streaming fallback (> FIRST_CHUNK_ROWS + STREAM_CHUNK_ROWS)
        let (tx2, rx2) = oneshot::channel();
        let handle = std::thread::spawn(move || {
            let mut s = String::new();
            let p = ParamVec::new();
            let c = duckdb::Connection::open_in_memory().expect("open2");
            let mut st = c
                .prepare("SELECT range AS id FROM range(0, 1500)")
                .expect("prep2");
            handle_query_rows_fallback(&mut st, &p, &mut s, tx2);
        });
        let init2 = rx2.await.expect("recv2").expect("init2");
        let QueryInit::Stream {
            schema,
            initial,
            rx: chunk_rx,
        } = init2
        else {
            panic!("expected Stream");
        };
        let mut stream_res = DuckDbQueryResult::streaming(schema, initial, chunk_rx);
        let mut total = 0usize;
        while let Some(batch) = stream_res.next_batch().await.expect("batch") {
            total += batch.num_rows();
        }
        assert_eq!(total, 1500);
        handle.join().expect("join");

        // Early receiver drop during streaming fallback
        let (tx3, rx3) = oneshot::channel();
        let handle3 = std::thread::spawn(move || {
            let mut s = String::new();
            let p = ParamVec::new();
            let c = duckdb::Connection::open_in_memory().expect("open3");
            let mut st = c
                .prepare("SELECT range AS id FROM range(0, 5000)")
                .expect("prep3");
            handle_query_rows_fallback(&mut st, &p, &mut s, tx3);
        });
        let init3 = rx3.await.expect("recv3").expect("init3");
        drop(init3);
        handle3.join().expect("join3");
    }

    #[tokio::test]
    async fn test_handle_query_rows_fallback_errors() {
        let conn = duckdb::Connection::open_in_memory().expect("open");
        let mut scratch = String::new();
        let empty_params = ParamVec::new();

        // Error in stmt.query (missing param)
        let mut param_stmt = conn.prepare("SELECT ?").expect("prep param");
        let (tx4, rx4) = oneshot::channel();
        handle_query_rows_fallback(&mut param_stmt, &empty_params, &mut scratch, tx4);
        assert!(rx4.await.expect("recv4").is_err());

        // Error in first chunk push_duckdb_row (unsupported LIST)
        let mut bad_stmt = conn.prepare("SELECT [1, 2]").expect("prep bad");
        let (tx5, rx5) = oneshot::channel();
        handle_query_rows_fallback(&mut bad_stmt, &empty_params, &mut scratch, tx5);
        assert!(rx5.await.expect("recv5").is_err());

        // Error on overflow row (row index 128)
        let mut ov_stmt = conn
            .prepare("SELECT CASE WHEN range >= 128 THEN [1] ELSE NULL END FROM range(0, 130)")
            .expect("prep ov");
        let (tx6, rx6) = oneshot::channel();
        handle_query_rows_fallback(&mut ov_stmt, &empty_params, &mut scratch, tx6);
        assert!(rx6.await.expect("recv6").is_err());

        // Error during subsequent stream chunk
        let (tx7, rx7) = oneshot::channel();
        let handle7 = std::thread::spawn(move || {
            let mut s = String::new();
            let p = ParamVec::new();
            let c = duckdb::Connection::open_in_memory().expect("open7");
            let mut st = c
                .prepare("SELECT CASE WHEN range = 135 THEN [1] ELSE NULL END FROM range(0, 140)")
                .expect("prep7");
            handle_query_rows_fallback(&mut st, &p, &mut s, tx7);
        });
        let init7 = rx7.await.expect("recv7").expect("init7");
        let QueryInit::Stream {
            schema,
            initial,
            rx: rx_err,
        } = init7
        else {
            panic!("expected Stream");
        };
        let mut err_stream = DuckDbQueryResult::streaming(schema, initial, rx_err);
        let mut saw_err = false;
        loop {
            match err_stream.next_batch().await {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    saw_err = true;
                    break;
                }
            }
        }
        assert!(saw_err);
        handle7.join().expect("join7");
    }

    #[tokio::test]
    async fn test_handle_query_rows_fallback_runtime_errors() {
        let conn = duckdb::Connection::open_in_memory().expect("open");
        let mut scratch = String::new();
        let empty_params = ParamVec::new();

        // Runtime rows.next() error in first chunk and in subsequent stream chunk
        let mut err_first = conn
            .prepare("SELECT CAST('bad' AS INTEGER)")
            .expect("prep err first");
        let (tx8, rx8) = oneshot::channel();
        handle_query_rows_fallback(&mut err_first, &empty_params, &mut scratch, tx8);
        assert!(rx8.await.expect("recv8").is_err());

        let (tx9, rx9) = oneshot::channel();
        let handle9 = std::thread::spawn(move || {
            let mut s = String::new();
            let p = ParamVec::new();
            let c = duckdb::Connection::open_in_memory().expect("open9");
            let mut st = c
                .prepare(
                    "SELECT CAST(CASE WHEN range = 200 THEN 'bad' ELSE CAST(range AS VARCHAR) END AS INTEGER) \
                     FROM range(0, 300)",
                )
                .expect("prep9");
            handle_query_rows_fallback(&mut st, &p, &mut s, tx9);
        });
        assert!(rx9.await.expect("recv9").is_err());
        handle9.join().expect("join9");
    }

    #[tokio::test]
    async fn test_additional_data_types_and_interval_error() -> Result<()> {
        use rsql_driver::TransactionExt;
        let driver = Driver;
        let mut conn = driver.connect(DATABASE_URL).await?;

        let mut result = conn
            .query(
                "SELECT NULL, CAST(123456789012345678901234567890 AS HUGEINT), \
                 TIMESTAMP_S '2022-01-01 00:00:00', TIMESTAMP_MS '2022-01-01 00:00:00.123', \
                 TIMESTAMP_NS '2022-01-01 00:00:00.123456789'",
                (),
            )
            .await?;
        let row = result.next().await?.expect("row");
        assert_eq!(row.get_ref(0)?, ValueRef::Null);
        assert!(matches!(
            row.get_ref(1)?,
            ValueRef::I128(123_456_789_012_345_678_901_234_567_890)
                | ValueRef::Str("123456789012345678901234567890")
        ));
        assert!(matches!(row.get_ref(2)?, ValueRef::DateTime(_)));
        assert!(matches!(row.get_ref(3)?, ValueRef::DateTime(_)));
        assert!(matches!(row.get_ref(4)?, ValueRef::DateTime(_)));
        assert!(result.next().await?.is_none());
        drop(result);

        // Unsupported DuckDB type (INTERVAL) triggers UnsupportedColumnType error
        assert!(conn.query("SELECT INTERVAL 1 DAY", ()).await.is_err());

        // Exercise dirty/reset and SQL transaction rollback on drop
        assert!(!conn.is_dirty());
        let _ = conn
            .execute("CREATE TABLE duck_tx (id INTEGER)", ())
            .await?;
        let mut tx = conn.begin().await?;
        let _ = tx.execute("INSERT INTO duck_tx VALUES (1)", ()).await?;
        drop(tx);
        assert!(conn.is_dirty());
        conn.reset().await?;
        assert!(!conn.is_dirty());
        let count: (i64,) = conn
            .query_one_as("SELECT COUNT(*) FROM duck_tx", ())
            .await?;
        assert_eq!(count, (0,));

        conn.close().await?;
        Ok(())
    }
}
