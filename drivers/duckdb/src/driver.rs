use crate::metadata;
#[cfg(test)]
use crate::results::push_duckdb_row;
use crate::results::{
    DuckDbArrowBatch, DuckDbQueryResult, build_arrow_result_schema, first_unsupported_arrow_field,
};
use file_type::FileType;
#[cfg(test)]
use rsql_driver::ColumnChunk;
use rsql_driver::{
    DynConnectionRef, Error, ErrorKind, Metadata, Result, ResultSchema, Statement,
    StatementMetadata, TypedConnection, TypedDriver, UrlExtension, ValueRef,
    default_match_statement, redact_url,
};
use smallvec::SmallVec;
use sqlparser::ast::Statement as SqlStatement;
use sqlparser::dialect::{Dialect, DuckDbDialect};
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;
use tokio::sync::{mpsc, oneshot};
use url::Url;

#[cfg(test)]
const FIRST_CHUNK_ROWS: usize = 128;
#[cfg(test)]
const FIRST_CHUNK_INITIAL_CAP: usize = 16;
#[cfg(test)]
const STREAM_CHUNK_ROWS: usize = 1024;
const STREAM_CHANNEL_BOUND: usize = 4;

type ParamVec = SmallVec<duckdb::types::Value, 8>;

enum QueryInit {
    #[cfg(test)]
    Single(ColumnChunk),
    #[cfg(test)]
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

impl QueryInit {
    fn into_result(self) -> DuckDbQueryResult<'static> {
        match self {
            #[cfg(test)]
            Self::Single(chunk) => DuckDbQueryResult::single(chunk),
            #[cfg(test)]
            Self::Stream {
                schema,
                initial,
                rx,
            } => DuckDbQueryResult::streaming(schema, initial, rx),
            Self::ArrowSingle { schema, batch } => DuckDbQueryResult::arrow_single(schema, batch),
            Self::ArrowStream {
                schema,
                initial,
                rx,
            } => DuckDbQueryResult::arrow_stream(schema, initial, rx),
        }
    }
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

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        Connection::new(url).await
    }

    fn supports_file_type(&self, file_type: &FileType) -> bool {
        file_type.extensions().contains(&"duckdb")
    }
}

rsql_driver::impl_dyn_driver!(Driver);

/// Active `DuckDB` connection running on a dedicated worker thread.
///
/// Callers running on a single-threaded (`CurrentThread`) Tokio runtime should invoke
/// [`TypedConnection::close`] before dropping a `ScopedConnection` (or temporary database file)
/// so the worker thread releases `.duckdb`/`.wal` handles synchronously before temp-file cleanup on
/// Windows.
pub struct Connection {
    url: String,
    cmd_tx: Option<std_mpsc::Sender<WorkerCommand>>,
    interrupt: Option<Arc<duckdb::InterruptHandle>>,
    worker: Option<JoinHandle<()>>,
    dirty: bool,
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("url", &redact_url(&self.url))
            .field("open", &self.cmd_tx.is_some())
            .finish_non_exhaustive()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(interrupt) = self.interrupt.take() {
            interrupt.interrupt();
        }
        drop(self.cmd_tx.take());
        if let Some(worker) = self.worker.take() {
            match tokio::runtime::Handle::try_current() {
                Ok(handle)
                    if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
                {
                    // Release `.duckdb`/`.wal` handles synchronously on multi-thread runtimes
                    // before any enclosing `ScopedConnection` cleans up its temp directory.
                    tokio::task::block_in_place(move || {
                        drop(worker.join());
                    });
                }
                Ok(_) => {
                    // Never block a `CurrentThread` Tokio reactor inside `Drop`; the interrupted
                    // worker will exit asynchronously once its channel disconnects.
                    drop(worker);
                }
                Err(_) => {
                    // Outside any Tokio runtime, joining synchronously is safe.
                    drop(worker.join());
                }
            }
        }
    }
}

const ALLOWED_DUCKDB_URL_OPTIONS: &[&str] = &[
    "access_mode",
    "threads",
    "memory_limit",
    "max_memory",
    "default_order",
    "default_null_order",
    "preserve_insertion_order",
];

fn open_duckdb_connection(parsed_url: &Url) -> Result<duckdb::Connection> {
    let file_path = match parsed_url.to_file() {
        Ok(path) => Some(path),
        Err(err) if matches!(err.kind(), ErrorKind::InvalidUrl(_)) => return Err(err),
        Err(_) => None,
    };
    let mut config = duckdb::Config::default();
    for (key, value) in parsed_url.query_pairs() {
        let key_lower = key.to_ascii_lowercase();
        if matches!(key_lower.as_str(), "allow_unc" | "max_decompressed_bytes") {
            // Handled by URL path validation / compressed-wrapper delegation; not a DuckDB option.
            continue;
        }
        if key_lower == "enable_external_access" {
            if !matches!(value.to_ascii_lowercase().as_str(), "false" | "0") {
                return Err(Error::invalid_url(
                    "DuckDB URL parameter 'enable_external_access' may only be set to false",
                ));
            }
        } else if !ALLOWED_DUCKDB_URL_OPTIONS.contains(&key_lower.as_str()) {
            return Err(Error::invalid_url(format!(
                "Unsupported DuckDB configuration option '{key}'"
            )));
        }
        config = config
            .with(key_lower.as_str(), value.as_ref())
            .map_err(|_err| {
                Error::invalid_url(format!(
                    "Invalid value for DuckDB configuration option '{key}'"
                ))
            })?;
    }
    let conn = match file_path {
        Some(path) => duckdb::Connection::open_with_flags(path, config),
        None => duckdb::Connection::open_in_memory_with_flags(config),
    };
    conn.map_err(|err| Error::connection(err.to_string()))
}

impl Connection {
    pub(crate) async fn new(url: &str) -> Result<Self> {
        let parsed_url = Url::parse(url)?;

        let (cmd_tx, cmd_rx) = std_mpsc::channel::<WorkerCommand>();
        let (init_tx, init_rx) = oneshot::channel::<Result<Arc<duckdb::InterruptHandle>>>();

        let worker = std::thread::Builder::new()
            .name("rsql-duckdb".to_string())
            .spawn(move || run_worker(&parsed_url, init_tx, &cmd_rx))
            .map_err(Error::connection_from)?;

        Self::finish_startup(url, cmd_tx, worker, init_rx).await
    }

    async fn finish_startup(
        url: &str,
        cmd_tx: std_mpsc::Sender<WorkerCommand>,
        worker: JoinHandle<()>,
        init_rx: oneshot::Receiver<Result<Arc<duckdb::InterruptHandle>>>,
    ) -> Result<Self> {
        match init_rx.await {
            Ok(Ok(interrupt)) => Ok(Self {
                url: url.to_string(),
                cmd_tx: Some(cmd_tx),
                interrupt: Some(interrupt),
                worker: Some(worker),
                dirty: false,
            }),
            Ok(Err(err)) => {
                drop(tokio::task::spawn_blocking(move || drop(worker.join())).await);
                Err(err)
            }
            Err(_) => {
                drop(tokio::task::spawn_blocking(move || drop(worker.join())).await);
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
        Ok(init.into_result())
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
        self.dirty || self.cmd_tx.is_none()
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
        let result = async {
            if let Some(tx) = self.cmd_tx.take() {
                let (reply_tx, reply_rx) = oneshot::channel();
                if tx.send(WorkerCommand::Close { reply: reply_tx }).is_ok() {
                    let res = reply_rx.await.map_err(|_err| {
                        Error::connection("DuckDB worker dropped close response")
                    })?;
                    return res;
                }
            }
            Ok(())
        }
        .await;
        if let Some(handle) = self.worker.take() {
            drop(tokio::task::spawn_blocking(move || drop(handle.join())).await);
        }
        result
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
    parsed_url: &Url,
    init_tx: oneshot::Sender<Result<Arc<duckdb::InterruptHandle>>>,
    cmd_rx: &std_mpsc::Receiver<WorkerCommand>,
) {
    let conn = match open_duckdb_connection(parsed_url) {
        Ok(conn) => {
            let interrupt = conn.interrupt_handle();
            if init_tx.send(Ok(interrupt)).is_err() {
                return;
            }
            conn
        }
        Err(err) => {
            drop(init_tx.send(Err(err)));
            return;
        }
    };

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
                handle_query(&conn, &sql, &params, reply);
            }
            WorkerCommand::Reset { reply } => {
                // Roll back any active transaction; only ignore the expected "no transaction is active" error.
                if let Err(err) = conn.execute_batch("ROLLBACK")
                    && !err.to_string().contains("no transaction is active")
                {
                    drop(reply.send(Err(map_duckdb_error(err))));
                    continue;
                }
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
    reply: oneshot::Sender<Result<QueryInit>>,
) {
    let mut stmt = match conn.prepare(sql) {
        Ok(stmt) => stmt,
        Err(err) => {
            drop(reply.send(Err(map_duckdb_error(err))));
            return;
        }
    };

    // Execute exactly once via DuckDB C++ streaming (`stream_arrow`). Never fall back to
    // `stmt.query(...)` after `stream_arrow` has executed, which would double-execute side-effecting
    // statements such as `INSERT ... RETURNING`.
    let stream = match stmt.stream_arrow(duckdb::params_from_iter(params.iter())) {
        Ok(stream) => stream,
        Err(err) => {
            drop(reply.send(Err(map_duckdb_error(err))));
            return;
        }
    };

    let arrow_schema = stream.get_schema();
    if let Some((col_name, data_type)) = first_unsupported_arrow_field(&arrow_schema) {
        drop(reply.send(Err(Error::unsupported_column_type(
            col_name.to_string(),
            data_type.to_string(),
        ))));
        return;
    }

    let schema = build_arrow_result_schema(&arrow_schema);
    let batches = stream.map(|result| {
        let batch = result.map_err(map_duckdb_error)?;
        DuckDbArrowBatch::from_record_batch(Arc::clone(&schema), &batch)
    });
    send_arrow_batches(Arc::clone(&schema), batches, reply);
}

// Peek at most two batches. Empty and single-batch queries need no channel,
// and either peek can fail before the caller receives a result.
fn send_arrow_batches(
    schema: Arc<ResultSchema>,
    mut batches: impl Iterator<Item = Result<DuckDbArrowBatch>>,
    reply: oneshot::Sender<Result<QueryInit>>,
) {
    let first = match batches.next() {
        Some(Ok(batch)) => batch,
        Some(Err(error)) => return drop(reply.send(Err(error))),
        None => {
            return drop(reply.send(Ok(QueryInit::ArrowSingle {
                schema,
                batch: None,
            })));
        }
    };
    let second = match batches.next() {
        Some(Ok(batch)) => batch,
        Some(Err(error)) => return drop(reply.send(Err(error))),
        None => {
            return drop(reply.send(Ok(QueryInit::ArrowSingle {
                schema,
                batch: Some(first),
            })));
        }
    };

    let (tx, rx) = mpsc::channel(STREAM_CHANNEL_BOUND);
    if reply
        .send(Ok(QueryInit::ArrowStream {
            schema,
            initial: first,
            rx,
        }))
        .is_err()
    {
        return;
    }
    for item in std::iter::once(Ok(second)).chain(batches) {
        if tx.blocking_send(item).is_err() {
            return;
        }
    }
}

#[cfg(test)]
fn open_rows<'s>(
    stmt: &'s mut duckdb::Statement<'_>,
    params: &ParamVec,
) -> Result<(duckdb::Rows<'s>, Arc<ResultSchema>)> {
    let rows = stmt
        .query(duckdb::params_from_iter(params.iter()))
        .map_err(map_duckdb_error)?;
    let schema = row_schema(rows.as_ref())?;
    Ok((rows, schema))
}

#[cfg(test)]
fn row_schema(stmt: Option<&duckdb::Statement<'_>>) -> Result<Arc<ResultSchema>> {
    let stmt = stmt.ok_or_else(|| Error::io("DuckDB query did not return row metadata"))?;
    Ok(ResultSchema::from_names(stmt.column_names()))
}

/// Appends one row and returns false when the result is exhausted.
#[cfg(test)]
fn append_next(
    rows: &mut duckdb::Rows<'_>,
    schema: &Arc<ResultSchema>,
    chunk: &mut ColumnChunk,
    scratch: &mut String,
) -> Result<bool> {
    let Some(row) = rows.next().map_err(map_duckdb_error)? else {
        return Ok(false);
    };
    push_duckdb_row(row, schema, chunk, scratch)?;
    Ok(true)
}

#[cfg(test)]
fn handle_query_rows_fallback(
    stmt: &mut duckdb::Statement<'_>,
    params: &ParamVec,
    scratch: &mut String,
    reply: oneshot::Sender<Result<QueryInit>>,
) {
    let (mut rows, schema) = match open_rows(stmt, params) {
        Ok(opened) => opened,
        Err(error) => {
            drop(reply.send(Err(error)));
            return;
        }
    };
    let mut first_chunk = ColumnChunk::with_capacity(Arc::clone(&schema), FIRST_CHUNK_INITIAL_CAP);
    let mut chunk = loop {
        if first_chunk.row_count() == FIRST_CHUNK_ROWS {
            let mut overflow = ColumnChunk::with_capacity(Arc::clone(&schema), STREAM_CHUNK_ROWS);
            match append_next(&mut rows, &schema, &mut overflow, scratch) {
                Ok(true) => break overflow,
                Ok(false) => drop(reply.send(Ok(QueryInit::Single(first_chunk)))),
                Err(error) => drop(reply.send(Err(error))),
            }
            return;
        }
        match append_next(&mut rows, &schema, &mut first_chunk, scratch) {
            Ok(true) => continue,
            Ok(false) => drop(reply.send(Ok(QueryInit::Single(first_chunk)))),
            Err(error) => drop(reply.send(Err(error))),
        }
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
        match append_next(&mut rows, &schema, &mut chunk, scratch) {
            Ok(true) if chunk.row_count() < STREAM_CHUNK_ROWS => {}
            Ok(true) => {
                if tx.blocking_send(Ok(chunk)).is_err() {
                    return;
                }
                chunk = ColumnChunk::with_capacity(Arc::clone(&schema), STREAM_CHUNK_ROWS);
            }
            Ok(false) => {
                if chunk.row_count() > 0 {
                    drop(tx.blocking_send(Ok(chunk)));
                }
                return;
            }
            Err(err) => {
                drop(tx.blocking_send(Err(err)));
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

fn value_ref_to_duckdb(value: &ValueRef<'_>) -> duckdb::types::Value {
    const EPOCH_DATE: jiff::civil::Date = jiff::civil::date(1970, 1, 1);
    const EPOCH_DATETIME: jiff::civil::DateTime = jiff::civil::date(1970, 1, 1).at(0, 0, 0, 0);

    match value {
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
        ValueRef::U128(v) => duckdb::types::Value::UHugeInt(*v),
        ValueRef::F32(v) => duckdb::types::Value::Float(*v),
        ValueRef::F64(v) => duckdb::types::Value::Double(*v),
        ValueRef::Decimal(v) => {
            let mantissa = v.mantissa();
            let mut abs = mantissa.unsigned_abs();
            let mut digits = 0u8;
            while abs > 0 {
                abs /= 10;
                digits = digits.saturating_add(1);
            }
            u8::try_from(v.scale())
                .ok()
                .and_then(|scale| {
                    let width = digits
                        .max(scale)
                        .clamp(1, duckdb::types::Decimal::MAX_WIDTH);
                    duckdb::types::Decimal::new(width, scale, mantissa).ok()
                })
                .map_or_else(
                    || duckdb::types::Value::Text(v.to_string()),
                    duckdb::types::Value::Decimal,
                )
        }
        ValueRef::Date(d) => EPOCH_DATE
            .duration_until(*d)
            .as_secs()
            .checked_div(86_400)
            .and_then(|days| i32::try_from(days).ok())
            .map_or_else(
                || duckdb::types::Value::Text(d.to_string()),
                duckdb::types::Value::Date32,
            ),
        ValueRef::Time(t) => {
            let micros = i64::from(t.hour()) * 3_600_000_000
                + i64::from(t.minute()) * 60_000_000
                + i64::from(t.second()) * 1_000_000
                + i64::from(t.subsec_nanosecond()) / 1_000;
            duckdb::types::Value::Time64(duckdb::types::TimeUnit::Microsecond, micros)
        }
        ValueRef::DateTime(dt) => {
            let micros = EPOCH_DATETIME.duration_until(*dt).as_micros();
            i64::try_from(micros).map_or_else(
                |_| duckdb::types::Value::Text(dt.to_string()),
                |m| duckdb::types::Value::Timestamp(duckdb::types::TimeUnit::Microsecond, m),
            )
        }
        ValueRef::Timestamp(ts) => {
            let micros = ts.as_microsecond();
            duckdb::types::Value::Timestamp(duckdb::types::TimeUnit::Microsecond, micros)
        }
        ValueRef::Str(v) | ValueRef::Json(v) => duckdb::types::Value::Text((*v).to_string()),
        ValueRef::Bytes(v) => duckdb::types::Value::Blob((*v).to_vec()),
        ValueRef::Uuid(u) => duckdb::types::Value::Text(u.to_string()),
        ValueRef::Array(items) => {
            let converted: Vec<duckdb::types::Value> = items
                .iter()
                .map(|item| value_ref_to_duckdb(&item.as_ref()))
                .collect();
            duckdb::types::Value::List(converted)
        }
        ValueRef::Map(entries) => {
            let pairs: Vec<(duckdb::types::Value, duckdb::types::Value)> = entries
                .iter()
                .map(|(k, v)| {
                    (
                        value_ref_to_duckdb(&k.as_ref()),
                        value_ref_to_duckdb(&v.as_ref()),
                    )
                })
                .collect();
            duckdb::types::Value::Map(duckdb::types::OrderedMap::from(pairs))
        }
    }
}

fn to_duckdb_params(params: &[ValueRef<'_>]) -> ParamVec {
    let mut out = ParamVec::with_capacity(params.len());
    for value in params {
        out.push(value_ref_to_duckdb(value));
    }
    out
}

#[cfg(test)]
mod test {
    use super::{
        FileType, ParamVec, QueryInit, ValueRef, handle_query_rows_fallback, map_duckdb_error,
        oneshot, to_duckdb_params,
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
    async fn test_worker_disconnect_and_dropped_responses() {
        // Simulate a worker that accepts requests but loses the response channel.
        let (tx, rx) = std::sync::mpsc::channel();
        let mut conn = super::Connection {
            url: DATABASE_URL.to_owned(),
            cmd_tx: Some(tx),
            interrupt: None,
            worker: Some(std::thread::spawn(move || {
                for command in rx {
                    drop(command);
                }
            })),
            dirty: true,
        };
        assert!(!conn.is_healthy().await);
        let err = conn
            .execute_refs("SELECT 1", &[])
            .await
            .expect_err("no reply");
        assert!(matches!(err.kind(), ErrorKind::Connection(_)));
        assert!(conn.query_refs("SELECT 1", &[]).await.is_err());
        assert!(conn.execute_batch("SELECT 1").await.is_err());
        assert!(conn.reset().await.is_err());
        assert!(conn.is_dirty());
        assert!(conn.close().await.is_err());
        // Retrying close must still join the worker.
        conn.close().await.expect("idempotent close");
        assert!(conn.worker.is_none());

        let (tx, rx) = std::sync::mpsc::channel();
        drop(rx);
        conn.cmd_tx = Some(tx);
        assert!(!conn.is_healthy().await);
        assert!(conn.reset().await.is_err());
        conn.close().await.expect("disconnected worker");
    }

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

        // Match statement Query (including EXPLAIN) and Unknown fallback
        assert!(matches!(
            connection.parse_sql("SELECT 1"),
            StatementMetadata::Query
        ));
        assert!(matches!(
            connection.parse_sql("EXPLAIN SELECT 1"),
            StatementMetadata::Query
        ));
        assert!(matches!(
            connection.parse_sql("SET threads = 1"),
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

    async fn count_batches(
        connection: &mut super::Connection,
        sql: &str,
    ) -> Result<(usize, usize)> {
        let mut result = connection.query(sql, ()).await?;
        let mut batches = 0;
        let mut rows = 0;
        while let Some(batch) = result.next_batch().await? {
            batches += 1;
            rows += batch.num_rows();
        }
        Ok((batches, rows))
    }

    #[tokio::test]
    async fn test_arrow_batch_streaming_and_all_param_types() -> Result<()> {
        let driver = Driver;
        let mut connection = rsql_driver::TypedDriver::connect(&driver, DATABASE_URL).await?;

        let (batches, rows) =
            count_batches(&mut connection, "SELECT range AS id FROM range(0, 5000)").await?;
        assert!(batches >= 2);
        assert_eq!(rows, 5000);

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
        // Errors may surface on execution or when fetching a later batch.
        assert!(count_batches(&mut connection,
              "SELECT CAST(CASE WHEN range = 50000 THEN 'x' ELSE CAST(range AS VARCHAR) END AS INTEGER) FROM range(0, 60000)"
        ).await.is_err());

        // Complex Arrow types (LIST / STRUCT / MAP) decode cleanly to formatted string values
        for sql in [
            "SELECT [1, 2, 3]",
            "SELECT {'a': 1}",
            "SELECT MAP {'k': 'v'}",
        ] {
            let mut res = connection.query(sql, ()).await?;
            let row = res.next().await?.expect("complex type row");
            let val = row.get::<&str>(0)?;
            assert!(!val.is_empty(), "empty formatted value for {sql}");
        }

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
        assert!(matches!(init, QueryInit::Single(_)));
        let mut single_res = init.into_result();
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
        assert!(matches!(init2, QueryInit::Stream { .. }));
        let mut stream_res = init2.into_result();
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

        let missing = super::row_schema(None).expect_err("missing row metadata");
        assert!(missing.to_string().contains("did not return row metadata"));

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
        assert!(matches!(init7, QueryInit::Stream { .. }));
        let mut err_stream = init7.into_result();
        assert!(
            err_stream
                .next_batch()
                .await
                .expect("first batch")
                .is_some()
        );
        assert!(err_stream.next_batch().await.is_err());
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

        // Complex DuckDB types (INTERVAL, LIST, STRUCT, MAP) are formatted cleanly via Arrow display
        let mut complex = conn
            .query(
                "SELECT INTERVAL 1 DAY, [1, 2], {'a': 1, 'b': 'hi'}, MAP {'k': 'v'}",
                (),
            )
            .await?;
        let complex_row = complex.next().await?.expect("complex row");
        assert!(!complex_row.get_ref(0)?.is_null());
        assert_eq!(complex_row.get_ref(1)?.as_str(), Some("[1, 2]"));
        assert!(complex_row.get_ref(2)?.as_str().is_some());
        assert!(complex_row.get_ref(3)?.as_str().is_some());
        drop(complex);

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

    #[tokio::test]
    async fn test_interrupted_worker_startup() {
        use super::{Connection, Url, run_worker, std_mpsc};
        let (commands, receiver) = std_mpsc::channel();
        let (ready, startup) = oneshot::channel();
        let worker = std::thread::spawn(move || drop(ready));
        let err = Connection::finish_startup(DATABASE_URL, commands, worker, startup)
            .await
            .expect_err("missing startup response");
        assert!(matches!(err.kind(), ErrorKind::Connection(_)));

        let (ready, startup) = oneshot::channel();
        drop(startup);
        let parsed = Url::parse(DATABASE_URL).expect("valid duckdb URL");
        run_worker(&parsed, ready, &receiver);
    }

    #[test]
    fn arrow_stream_errors_and_cancelled_receivers() {
        use super::{DuckDbArrowBatch, build_arrow_result_schema, send_arrow_batches};
        use duckdb::arrow::array::{ArrayRef, Int32Array, RecordBatch};
        use std::sync::Arc;
        let column: ArrayRef = Arc::new(Int32Array::from(vec![1]));
        let batch = RecordBatch::try_from_iter([("i", column)]).unwrap();
        let schema = build_arrow_result_schema(&batch.schema());
        let good = || DuckDbArrowBatch::from_record_batch(Arc::clone(&schema), &batch);
        let failed = || Err(rsql_driver::Error::io("stream error"));
        for batches in [vec![failed()], vec![good(), failed()]] {
            let (tx, rx) = oneshot::channel();
            send_arrow_batches(Arc::clone(&schema), batches.into_iter(), tx);
            assert!(rx.blocking_recv().unwrap().is_err());
        }
        let (tx, rx) = oneshot::channel();
        drop(rx);
        send_arrow_batches(Arc::clone(&schema), [good(), good()].into_iter(), tx);

        let (tx, rx) = oneshot::channel();
        send_arrow_batches(
            Arc::clone(&schema),
            [good(), good(), failed()].into_iter(),
            tx,
        );
        let mut result = rx.blocking_recv().unwrap().unwrap().into_result();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                assert_eq!(result.next_batch().await.unwrap().unwrap().num_rows(), 1);
                assert_eq!(result.next_batch().await.unwrap().unwrap().num_rows(), 1);
                assert!(result.next_batch().await.is_err());
            });
    }

    #[test]
    fn fallback_cancelled_before_initial_reply() {
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let mut stmt = conn.prepare("SELECT range FROM range(129)").unwrap();
        let (tx, rx) = oneshot::channel();
        drop(rx);
        handle_query_rows_fallback(&mut stmt, &ParamVec::new(), &mut String::new(), tx);
    }

    #[tokio::test]
    async fn fallback_at_exact_chunk_boundaries() {
        for count in [
            super::FIRST_CHUNK_ROWS,
            super::FIRST_CHUNK_ROWS + super::STREAM_CHUNK_ROWS,
        ] {
            let (tx, rx) = oneshot::channel();
            let worker = std::thread::spawn(move || {
                let db = duckdb::Connection::open_in_memory().unwrap();
                let mut stmt = db
                    .prepare(&format!("SELECT range FROM range({count})"))
                    .unwrap();
                handle_query_rows_fallback(&mut stmt, &ParamVec::new(), &mut String::new(), tx);
            });
            let mut rows = rx.await.unwrap().unwrap().into_result();
            let mut total = 0;
            while let Some(batch) = rows.next_batch().await.unwrap() {
                assert!(batch.num_rows() > 0);
                total += batch.num_rows();
            }
            assert_eq!(total, count);
            worker.join().unwrap();
        }
    }

    #[tokio::test]
    async fn test_side_effect_query_not_double_executed() -> Result<()> {
        let driver = Driver;
        let mut conn = driver.connect(DATABASE_URL).await?;
        let _ = conn.execute("CREATE SEQUENCE seq_once START 1", ()).await?;
        let _ = conn
            .execute("CREATE TABLE once_t (id BIGINT, tag UUID)", ())
            .await?;

        // LIST column in RETURNING executes exactly once and returns formatted list
        let mut list_res = conn
            .query(
                "INSERT INTO once_t VALUES (nextval('seq_once'), gen_random_uuid()) RETURNING id, [1, 2]",
                (),
            )
            .await?;
        let list_row = list_res.next().await?.expect("list row");
        assert_eq!(list_row.get::<i64>(0)?, 1);
        assert_eq!(list_row.get_ref(1)?.as_str(), Some("[1, 2]"));
        assert!(list_res.next().await?.is_none());
        drop(list_res);
        let count_after_list: (i64,) = conn.query_one_as("SELECT COUNT(*) FROM once_t", ()).await?;
        assert_eq!(
            count_after_list.0, 1,
            "INSERT ... RETURNING executed more than once: {} rows",
            count_after_list.0
        );

        // UUID column in RETURNING executes exactly once and returns valid row
        let mut qr = conn
            .query(
                "INSERT INTO once_t VALUES (nextval('seq_once'), gen_random_uuid()) RETURNING id, tag",
                (),
            )
            .await?;
        let row = qr.next().await?.expect("returned row");
        assert!(row.get::<i64>(0)? >= 1);
        assert_ne!(row.get_ref(1)?, ValueRef::Null);
        assert!(qr.next().await?.is_none());
        drop(qr);

        let count_after_uuid: (i64,) = conn.query_one_as("SELECT COUNT(*) FROM once_t", ()).await?;
        assert_eq!(count_after_uuid.0, count_after_list.0 + 1);

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_duckdb_url_config_options() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "rsql_duckdb_opts_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("readonly.duckdb");
        let base_url = rsql_driver::file_path_to_url("duckdb", &db_path, "");

        let mut writer_conn = Driver.connect(&base_url).await?;
        let _ = writer_conn
            .execute("CREATE TABLE items (id INTEGER)", ())
            .await?;
        let _ = writer_conn
            .execute("INSERT INTO items VALUES (1)", ())
            .await?;
        writer_conn.close().await?;

        let mut readonly_conn = Driver
            .connect(&format!("{base_url}?access_mode=read_only"))
            .await?;
        let count: (i64,) = readonly_conn
            .query_one_as("SELECT COUNT(*) FROM items", ())
            .await?;
        assert_eq!(count, (1,));
        assert!(
            readonly_conn
                .execute("INSERT INTO items VALUES (2)", ())
                .await
                .is_err()
        );
        readonly_conn.close().await?;

        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[tokio::test]
    async fn test_duckdb_rejects_dangerous_and_unknown_url_options() -> Result<()> {
        for bad in [
            "duckdb://?allow_unsigned_extensions=true",
            "duckdb://?custom_extension_repository=https://evil.example",
            "duckdb://?enable_external_access=true",
            "duckdb://?s3_secret_access_key=SUPERSECRET",
            "duckdb:///tmp/bad%00.duckdb",
            "duckdb:////attacker/share/evil.duckdb",
        ] {
            let err = Driver
                .connect(bad)
                .await
                .expect_err("dangerous DuckDB option must be rejected");
            assert!(
                !err.to_string().contains("SUPERSECRET"),
                "error must not leak option value: {err}"
            );
        }

        // Delegation options (`allow_unc`, `max_decompressed_bytes`) are accepted and TIMESTAMPTZ
        // decodes as `ValueRef::Timestamp` while native Array/Decimal/Date/Time params bind cleanly.
        let mut conn = Driver
            .connect("duckdb://?max_decompressed_bytes=1048576&allow_unc=false")
            .await?;
        let mut ts_qr = conn
            .query("SELECT TIMESTAMPTZ '2026-01-02 03:04:05+00'", ())
            .await?;
        let ts_row = ts_qr.next().await?.expect("timestamptz row");
        assert!(matches!(ts_row.get_ref(0)?, ValueRef::Timestamp(_)));
        drop(ts_qr);

        let arr = Value::Array(vec![Value::I32(10), Value::I32(20)]);
        let mut arr_qr = conn
            .query_refs(
                "SELECT ?",
                &[ValueRef::Array(match &arr {
                    Value::Array(items) => items.as_slice(),
                    _ => &[],
                })],
            )
            .await?;
        let arr_row = arr_qr.next().await?.expect("array param row");
        assert!(arr_row.get_ref(0)?.to_string().contains("10"));
        drop(arr_qr);
        conn.close().await?;

        let err = Driver
            .connect("duckdb://?threads=NOT_A_NUMBER_SECRET")
            .await
            .expect_err("invalid threads value must fail");
        assert!(
            !err.to_string().contains("NOT_A_NUMBER_SECRET"),
            "error must not echo invalid value: {err}"
        );

        let mut conn = Driver
            .connect("duckdb://?enable_external_access=false&threads=1")
            .await?;
        let one: (i64,) = conn.query_one_as("SELECT 1", ()).await?;
        assert_eq!(one, (1,));
        conn.close().await?;

        // Verify read-only session hardening statements execute cleanly on DuckDB (HIGH-4)
        let mut ro_conn = Driver.connect("duckdb://").await?;
        let _ = ro_conn
            .execute("SET autoload_known_extensions = false", ())
            .await?;
        let _ = ro_conn
            .execute("SET autoinstall_known_extensions = false", ())
            .await?;
        let _ = ro_conn
            .execute("SET enable_external_access = false", ())
            .await?;
        // Once external access is disabled, replacement scan file reads must fail.
        assert!(
            ro_conn
                .query("SELECT * FROM 'nonexistent_secret.csv'", ())
                .await
                .is_err()
        );
        ro_conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_closed_pooled_connection_is_evicted_not_reused() -> Result<()> {
        use rsql_driver::{Pool, PoolConfig, TypedConnection, TypedConnectionExt};

        let pool = Pool::new(
            Driver,
            DATABASE_URL,
            PoolConfig {
                max_connections: 1,
                test_before_acquire: false,
                ..Default::default()
            },
        );

        let mut conn = pool.get().await?;
        assert!(!conn.is_dirty());
        conn.close().await?;
        assert!(conn.is_dirty());
        assert!(conn.reset().await.is_err());
        drop(conn);

        let mut conn2 = pool.get().await?;
        assert!(!conn2.is_dirty());
        let one: (i64,) = conn2.query_one_as("SELECT 1", ()).await?;
        assert_eq!(one, (1,));
        drop(conn2);
        pool.close_idle().await;
        Ok(())
    }
}
