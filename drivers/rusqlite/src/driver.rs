use crate::results::{RusqliteQueryResult, push_rusqlite_row};
use rsql_driver::{
    BoxFuture, ColumnBatch, ColumnChunk, ColumnInfo, DataType, DynConnectionRef, DynTransaction,
    Error, Metadata, Result, ResultSchema, Statement, StatementMetadata, Transaction,
    TypedConnection, TypedDriver, TypedTransaction, UrlExtension, ValueRef,
    default_match_statement, may_invalidate_schema, redact_url,
};
use smallvec::SmallVec;
use sqlparser::ast::Statement as SqlStatement;
use sqlparser::dialect::{Dialect, SQLiteDialect};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;
use tokio::sync::{mpsc, oneshot};
use url::Url;

const FIRST_CHUNK_ROWS: usize = 128;
const FIRST_CHUNK_INITIAL_CAP: usize = 4;
const STREAM_CHUNK_ROWS: usize = 1024;
const STREAM_CHANNEL_BOUND: usize = 4;
const SCHEMA_CACHE_MAX: usize = 256;

type ParamVec = SmallVec<rusqlite::types::Value, 8>;

enum SqlText {
    Owned(String),
    Shared(Arc<str>),
}

impl SqlText {
    fn as_str(&self) -> &str {
        match self {
            Self::Owned(s) => s.as_str(),
            Self::Shared(s) => s.as_ref(),
        }
    }
}

enum QueryInit {
    Single {
        chunk: ColumnChunk,
        recycle_tx: std_mpsc::SyncSender<ColumnChunk>,
    },
    Stream {
        schema: Arc<ResultSchema>,
        initial: ColumnChunk,
        rx: mpsc::Receiver<Result<ColumnChunk>>,
        recycle_tx: std_mpsc::SyncSender<ColumnChunk>,
    },
}

enum WorkerCommand {
    Execute {
        sql: SqlText,
        params: ParamVec,
        reply: oneshot::Sender<Result<u64>>,
    },
    ExecuteBatch {
        sql: String,
        reply: oneshot::Sender<Result<u64>>,
    },
    Prepare {
        sql: String,
        reply: oneshot::Sender<Result<Arc<ResultSchema>>>,
    },
    Query {
        sql: SqlText,
        params: ParamVec,
        schema: Option<Arc<ResultSchema>>,
        reply: oneshot::Sender<Result<QueryInit>>,
    },
    Begin {
        reply: oneshot::Sender<Result<()>>,
    },
    Commit {
        reply: oneshot::Sender<Result<()>>,
    },
    Rollback {
        reply: oneshot::Sender<Result<()>>,
    },
    RollbackNoReply,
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

impl Driver {
    /// Opens a direct single-thread synchronous [`LocalConnection`](crate::LocalConnection)
    /// without spawning a worker thread or copying rows through channels.
    ///
    /// # Errors
    /// Returns an error if `url` is invalid or `SQLite` fails to open the database.
    pub fn connect_local(&self, url: &str) -> Result<crate::LocalConnection> {
        crate::LocalConnection::open(url)
    }
}

impl TypedDriver for Driver {
    type Connection = Connection;

    fn identifier(&self) -> &'static str {
        "rusqlite"
    }

    async fn connect(&self, url: &str) -> Result<Self::Connection> {
        Connection::new(url).await
    }
}

rsql_driver::impl_dyn_driver!(Driver);

pub struct Connection {
    url: String,
    cmd_tx: Option<std_mpsc::Sender<WorkerCommand>>,
    worker: Option<JoinHandle<()>>,
    dirty: bool,
}

/// Driver-native `SQLite` transaction running on the `rusqlite` worker thread.
///
/// Dropping a [`RusqliteTransaction`] without calling [`commit`](TypedTransaction::commit) or
/// [`rollback`](TypedTransaction::rollback) queues an immediate rollback on the worker thread and
/// synchronously marks the parent [`Connection`] dirty so
/// [`PooledConnection`](rsql_driver::PooledConnection) verifies cleanup or evicts it on return.
#[derive(Debug)]
pub struct RusqliteTransaction<'c> {
    connection: &'c mut Connection,
    finished: bool,
}

impl Drop for RusqliteTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.connection.dirty = true;
            if let Some(tx) = &self.connection.cmd_tx {
                drop(tx.send(WorkerCommand::RollbackNoReply));
            }
        }
    }
}

impl TypedTransaction for RusqliteTransaction<'_> {
    type QueryResult<'t>
        = RusqliteQueryResult<'t>
    where
        Self: 't;

    fn execute_refs<'t, 'p>(
        &'t mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<u64>> + Send
    where
        't: 'p,
    {
        self.connection.execute_refs(sql, params)
    }

    fn query_refs<'t, 'p>(
        &'t mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<Self::QueryResult<'t>>> + Send
    where
        't: 'p,
    {
        self.connection.query_refs(sql, params)
    }

    fn prepare<'t, 'p>(&'t mut self, sql: &'p str) -> impl Future<Output = Result<Statement>> + Send
    where
        't: 'p,
    {
        self.connection.prepare(sql)
    }

    fn execute_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<u64>> + Send
    where
        't: 'p,
    {
        self.connection.execute_prepared_refs(stmt, params)
    }

    fn query_prepared_refs<'t, 'p>(
        &'t mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> impl Future<Output = Result<Self::QueryResult<'t>>> + Send
    where
        't: 'p,
    {
        self.connection.query_prepared_refs(stmt, params)
    }

    async fn commit(mut self) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.connection
            .send_cmd(WorkerCommand::Commit { reply: reply_tx })?;
        reply_rx
            .await
            .map_err(|_err| Error::connection("rusqlite worker dropped commit response"))??;
        self.finished = true;
        Ok(())
    }

    async fn rollback(mut self) -> Result<()> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.connection
            .send_cmd(WorkerCommand::Rollback { reply: reply_tx })?;
        reply_rx
            .await
            .map_err(|_err| Error::connection("rusqlite worker dropped rollback response"))??;
        self.finished = true;
        Ok(())
    }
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
        // Dropping `cmd_tx` closes the worker channel so the background thread exits cleanly
        // without blocking an async runtime thread on `JoinHandle::join()`.
        drop(self.cmd_tx.take());
        drop(self.worker.take());
    }
}

fn encode_sqlite_uri_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(target_os = "windows")]
    let raw = raw.replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            other => encoded.push(other),
        }
    }
    encoded
}

/// Opens a [`rusqlite::Connection`] honoring `SQLite` URL query parameters (`mode`, `cache`,
/// `immutable`, `vfs`).
#[expect(
    clippy::too_many_lines,
    reason = "URL option parsing and SQLite URI/open-flag dispatch stay cohesive in one helper"
)]
pub(crate) fn open_rusqlite_connection(parsed_url: &Url) -> Result<rusqlite::Connection> {
    use rusqlite::OpenFlags;

    let file_path = match parsed_url.to_file() {
        Ok(path) => Some(path),
        Err(err) if matches!(err.kind(), rsql_driver::ErrorKind::InvalidUrl(_)) => {
            return Err(err);
        }
        Err(_) => None,
    };
    let mut mode: Option<String> = None;
    let mut cache: Option<String> = None;
    let mut immutable = false;
    let mut vfs: Option<String> = None;

    for (key, value) in parsed_url.query_pairs() {
        match key.as_ref() {
            "allow_unc" | "max_decompressed_bytes" => {
                // Handled by URL path validation / compressed-wrapper delegation; not a SQLite option.
            }
            "mode" => mode = Some(value.into_owned()),
            "cache" => cache = Some(value.into_owned()),
            "immutable" => {
                immutable = match value.to_ascii_lowercase().as_str() {
                    "true" | "1" => true,
                    "false" | "0" => false,
                    other => {
                        return Err(Error::invalid_url(format!(
                            "Invalid SQLite immutable value '{other}'; expected true, false, 1, or 0"
                        )));
                    }
                };
            }
            "vfs" => {
                if value.is_empty() {
                    return Err(Error::invalid_url("SQLite vfs parameter cannot be empty"));
                }
                vfs = Some(value.into_owned());
            }
            other => {
                return Err(Error::invalid_url(format!(
                    "Unsupported SQLite query parameter '{other}'"
                )));
            }
        }
    }

    let mut is_memory = file_path.is_none();
    let mut flags = match mode.as_deref() {
        Some("ro") => OpenFlags::SQLITE_OPEN_READ_ONLY,
        Some("rw") => OpenFlags::SQLITE_OPEN_READ_WRITE,
        Some("rwc") | None => OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
        Some("memory") => {
            is_memory = true;
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_MEMORY
        }
        Some(other) => {
            return Err(Error::invalid_url(format!(
                "Unsupported SQLite mode '{other}'; expected ro, rw, rwc, or memory"
            )));
        }
    };
    flags |= OpenFlags::SQLITE_OPEN_NO_MUTEX;

    let cache_mode = match cache.as_deref() {
        Some("shared") => {
            flags |= OpenFlags::SQLITE_OPEN_SHARED_CACHE;
            Some("shared")
        }
        Some("private") => {
            flags |= OpenFlags::SQLITE_OPEN_PRIVATE_CACHE;
            Some("private")
        }
        None => None,
        Some(other) => {
            return Err(Error::invalid_url(format!(
                "Unsupported SQLite cache '{other}'; expected shared or private"
            )));
        }
    };

    let conn = if is_memory {
        if let Some(name_path) = file_path {
            flags |= OpenFlags::SQLITE_OPEN_URI;
            let mut uri = format!("file:{}?mode=memory", encode_sqlite_uri_path(&name_path));
            if let Some(cache_str) = cache_mode {
                uri.push_str("&cache=");
                uri.push_str(cache_str);
            }
            match vfs.as_deref() {
                Some(vfs_name) => {
                    rusqlite::Connection::open_with_flags_and_vfs(uri, flags, vfs_name)
                }
                None => rusqlite::Connection::open_with_flags(uri, flags),
            }
        } else {
            match vfs.as_deref() {
                Some(vfs_name) => {
                    rusqlite::Connection::open_in_memory_with_flags_and_vfs(flags, vfs_name)
                }
                None => rusqlite::Connection::open_in_memory_with_flags(flags),
            }
        }
    } else if let Some(path) = file_path {
        if immutable {
            flags |= OpenFlags::SQLITE_OPEN_URI;
            let mut uri = Url::from_file_path(&path).map_or_else(
                |()| format!("file:{}", encode_sqlite_uri_path(&path)),
                String::from,
            );
            uri.push_str("?immutable=1");
            match vfs.as_deref() {
                Some(vfs_name) => {
                    rusqlite::Connection::open_with_flags_and_vfs(uri, flags, vfs_name)
                }
                None => rusqlite::Connection::open_with_flags(uri, flags),
            }
        } else {
            match vfs.as_deref() {
                Some(vfs_name) => {
                    rusqlite::Connection::open_with_flags_and_vfs(&path, flags, vfs_name)
                }
                None => rusqlite::Connection::open_with_flags(&path, flags),
            }
        }
    } else {
        rusqlite::Connection::open_in_memory_with_flags(flags)
    };
    conn.map_err(|err| Error::connection(err.to_string()))
}

impl Connection {
    pub(crate) async fn new(url: &str) -> Result<Self> {
        let parsed_url = Url::parse(url)?;

        let (cmd_tx, cmd_rx) = std_mpsc::channel::<WorkerCommand>();
        let (init_tx, init_rx) = oneshot::channel::<Result<()>>();

        let worker = std::thread::Builder::new()
            .name("rsql-rusqlite".to_string())
            .spawn(move || run_worker(&parsed_url, init_tx, &cmd_rx))
            .map_err(Error::connection_from)?;

        Self::finish_startup(url, cmd_tx, worker, init_rx).await
    }

    async fn finish_startup(
        url: &str,
        cmd_tx: std_mpsc::Sender<WorkerCommand>,
        worker: JoinHandle<()>,
        init_rx: oneshot::Receiver<Result<()>>,
    ) -> Result<Self> {
        match init_rx.await {
            Ok(Ok(())) => Ok(Self {
                url: url.to_string(),
                cmd_tx: Some(cmd_tx),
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
                    "rusqlite worker thread terminated during startup",
                ))
            }
        }
    }

    fn send_cmd(&self, cmd: WorkerCommand) -> Result<()> {
        let tx = self
            .cmd_tx
            .as_ref()
            .ok_or_else(|| Error::connection("rusqlite connection is closed"))?;
        tx.send(cmd)
            .map_err(|_err| Error::connection("rusqlite worker thread terminated"))
    }

    /// Starts a zero-boxing driver-native [`RusqliteTransaction`] on the worker thread.
    ///
    /// # Errors
    /// Returns an error if the connection is closed or executing `BEGIN` fails.
    pub async fn begin_transaction(&mut self) -> Result<RusqliteTransaction<'_>> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(WorkerCommand::Begin { reply: reply_tx })?;
        reply_rx
            .await
            .map_err(|_err| Error::connection("rusqlite worker dropped begin response"))??;
        Ok(RusqliteTransaction {
            connection: self,
            finished: false,
        })
    }
}

impl TypedConnection for Connection {
    type QueryResult<'c> = RusqliteQueryResult<'c>;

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
        let params = to_rusqlite_params(params)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(WorkerCommand::Execute {
            sql: SqlText::Owned(sql.to_string()),
            params,
            reply: reply_tx,
        })?;
        reply_rx
            .await
            .map_err(|_err| Error::connection("rusqlite worker dropped execute response"))?
    }

    async fn query_refs<'c, 'p>(
        &'c mut self,
        sql: &'p str,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let params = to_rusqlite_params(params)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(WorkerCommand::Query {
            sql: SqlText::Owned(sql.to_string()),
            params,
            schema: None,
            reply: reply_tx,
        })?;
        let init = reply_rx
            .await
            .map_err(|_err| Error::connection("rusqlite worker dropped query response"))??;
        Ok(match init {
            QueryInit::Single { chunk, recycle_tx } => {
                RusqliteQueryResult::single(chunk, recycle_tx)
            }
            QueryInit::Stream {
                schema,
                initial,
                rx,
                recycle_tx,
            } => RusqliteQueryResult::streaming(schema, initial, rx, recycle_tx),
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
        let schema = reply_rx
            .await
            .map_err(|_err| Error::connection("rusqlite worker dropped prepare response"))??;
        Ok(Statement::new(sql, schema))
    }

    async fn execute_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<u64>
    where
        'c: 'p,
    {
        let params = to_rusqlite_params(params)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(WorkerCommand::Execute {
            sql: SqlText::Shared(Arc::clone(stmt.effective_sql_arc())),
            params,
            reply: reply_tx,
        })?;
        reply_rx
            .await
            .map_err(|_err| Error::connection("rusqlite worker dropped execute response"))?
    }

    async fn query_prepared_refs<'c, 'p>(
        &'c mut self,
        stmt: &'p Statement,
        params: &'p [ValueRef<'p>],
    ) -> Result<Self::QueryResult<'c>>
    where
        'c: 'p,
    {
        let cached_schema = if stmt.schema().is_empty() {
            None
        } else {
            Some(Arc::clone(stmt.schema()))
        };
        let params = to_rusqlite_params(params)?;
        let (reply_tx, reply_rx) = oneshot::channel();
        self.send_cmd(WorkerCommand::Query {
            sql: SqlText::Shared(Arc::clone(stmt.effective_sql_arc())),
            params,
            schema: cached_schema,
            reply: reply_tx,
        })?;
        let init = reply_rx
            .await
            .map_err(|_err| Error::connection("rusqlite worker dropped query response"))??;
        Ok(match init {
            QueryInit::Single { chunk, recycle_tx } => {
                RusqliteQueryResult::single(chunk, recycle_tx)
            }
            QueryInit::Stream {
                schema,
                initial,
                rx,
                recycle_tx,
            } => RusqliteQueryResult::streaming(schema, initial, rx, recycle_tx),
        })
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
            .map_err(|_err| Error::connection("rusqlite worker dropped batch response"))?
    }

    fn begin<'c>(&'c mut self) -> BoxFuture<'c, Result<Box<dyn Transaction + 'c>>> {
        Box::pin(async move {
            let tx = self.begin_transaction().await?;
            Ok(Box::new(DynTransaction::new(tx)) as Box<dyn Transaction + 'c>)
        })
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
            .map_err(|_err| Error::connection("rusqlite worker dropped reset response"))??;
        self.dirty = false;
        Ok(())
    }

    async fn close(&mut self) -> Result<()> {
        let result = async {
            if let Some(tx) = self.cmd_tx.take() {
                let (reply_tx, reply_rx) = oneshot::channel();
                if tx.send(WorkerCommand::Close { reply: reply_tx }).is_ok() {
                    let res = reply_rx.await.map_err(|_err| {
                        Error::connection("rusqlite worker dropped close response")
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
        let metadata = rsql_driver_sqlite::get_metadata(&mut DynConnectionRef(self)).await?;
        Ok(Arc::new(metadata))
    }

    fn dialect(&self) -> Box<dyn Dialect> {
        Box::new(SQLiteDialect {})
    }

    fn match_statement(&self, statement: &SqlStatement) -> StatementMetadata {
        let default = default_match_statement(statement);
        match default {
            StatementMetadata::Unknown => match statement {
                // missing: DETACH DATABASE
                SqlStatement::CreateVirtualTable { .. } | SqlStatement::AttachDatabase { .. } => {
                    StatementMetadata::DDL
                }
                _ => StatementMetadata::Unknown,
            },
            other => other,
        }
    }
}

fn invalidate_worker_caches(
    conn: &rusqlite::Connection,
    schema_cache: &mut HashMap<String, Arc<ResultSchema>>,
) {
    schema_cache.clear();
    conn.flush_prepared_statement_cache();
}

fn handle_prepare(
    conn: &rusqlite::Connection,
    sql: &str,
    schema_cache: &mut HashMap<String, Arc<ResultSchema>>,
) -> Result<Arc<ResultSchema>> {
    let invalidates = !schema_cache.contains_key(sql) && may_invalidate_schema(sql);
    if invalidates {
        invalidate_worker_caches(conn, schema_cache);
        conn.prepare(sql)
            .map(|stmt| build_schema(&stmt))
            .map_err(map_rusqlite_error)
    } else {
        conn.prepare_cached(sql)
            .map(|stmt| {
                let schema = build_schema(&stmt);
                if schema_cache.len() >= SCHEMA_CACHE_MAX {
                    schema_cache.clear();
                }
                schema_cache.insert(sql.to_string(), Arc::clone(&schema));
                schema
            })
            .map_err(map_rusqlite_error)
    }
}

fn run_worker(
    parsed_url: &Url,
    init_tx: oneshot::Sender<Result<()>>,
    cmd_rx: &std_mpsc::Receiver<WorkerCommand>,
) {
    let conn = match open_rusqlite_connection(parsed_url) {
        Ok(conn) => {
            if init_tx.send(Ok(())).is_err() {
                return;
            }
            conn
        }
        Err(err) => {
            drop(init_tx.send(Err(err)));
            return;
        }
    };

    let mut schema_cache: HashMap<String, Arc<ResultSchema>> = HashMap::new();
    let (single_recycle_tx, single_recycle_rx) = std_mpsc::sync_channel::<ColumnChunk>(2);
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            WorkerCommand::Execute { sql, params, reply } => {
                let invalidates =
                    !schema_cache.contains_key(sql.as_str()) && may_invalidate_schema(sql.as_str());
                if invalidates {
                    invalidate_worker_caches(&conn, &mut schema_cache);
                }
                let res = handle_execute(&conn, sql.as_str(), &params, !invalidates);
                drop(reply.send(res));
            }
            WorkerCommand::ExecuteBatch { sql, reply } => {
                invalidate_worker_caches(&conn, &mut schema_cache);
                let res = conn
                    .execute_batch(&sql)
                    .map(|()| 0)
                    .map_err(map_rusqlite_error);
                drop(reply.send(res));
            }
            WorkerCommand::Prepare { sql, reply } => {
                drop(reply.send(handle_prepare(&conn, &sql, &mut schema_cache)));
            }
            WorkerCommand::Query {
                sql,
                params,
                schema,
                reply,
            } => {
                handle_query(
                    &conn,
                    sql.as_str(),
                    &params,
                    schema,
                    &mut schema_cache,
                    &single_recycle_tx,
                    &single_recycle_rx,
                    reply,
                );
            }
            WorkerCommand::Begin { reply } => {
                drop(reply.send(conn.execute_batch("BEGIN").map_err(map_rusqlite_error)));
            }
            WorkerCommand::Commit { reply } => {
                invalidate_worker_caches(&conn, &mut schema_cache);
                drop(reply.send(conn.execute_batch("COMMIT").map_err(map_rusqlite_error)));
            }
            WorkerCommand::Rollback { reply } => {
                invalidate_worker_caches(&conn, &mut schema_cache);
                drop(reply.send(rollback_if_active(&conn)));
            }
            WorkerCommand::RollbackNoReply => {
                invalidate_worker_caches(&conn, &mut schema_cache);
                drop(rollback_if_active(&conn));
            }
            WorkerCommand::Reset { reply } => {
                invalidate_worker_caches(&conn, &mut schema_cache);
                drop(reply.send(handle_reset(&conn)));
            }
            WorkerCommand::IsHealthy { reply } => {
                let ok = conn.query_row("SELECT 1", [], |_| Ok(())).is_ok();
                if reply.send(ok).is_err() {}
            }
            WorkerCommand::Close { reply } => {
                let res = conn.close().map_err(|(_conn, err)| map_rusqlite_error(err));
                drop(reply.send(res));
                return;
            }
        }
    }
}

fn rollback_if_active(conn: &rusqlite::Connection) -> Result<()> {
    if conn.is_autocommit() {
        Ok(())
    } else {
        conn.execute_batch("ROLLBACK").map_err(map_rusqlite_error)
    }
}

fn handle_reset(conn: &rusqlite::Connection) -> Result<()> {
    rollback_if_active(conn)?;
    conn.query_row("SELECT 1", [], |_| Ok(()))
        .map_err(map_rusqlite_error)
}

fn handle_execute(
    conn: &rusqlite::Connection,
    sql: &str,
    params: &ParamVec,
    use_cache: bool,
) -> Result<u64> {
    let rows = if use_cache {
        let mut stmt = conn.prepare_cached(sql).map_err(map_rusqlite_error)?;
        stmt.execute(rusqlite::params_from_iter(params.iter()))
            .map_err(map_rusqlite_error)?
    } else {
        let mut stmt = conn.prepare(sql).map_err(map_rusqlite_error)?;
        stmt.execute(rusqlite::params_from_iter(params.iter()))
            .map_err(map_rusqlite_error)?
    };
    Ok(rows as u64)
}

pub(crate) fn schema_matches_stmt(schema: &ResultSchema, stmt: &rusqlite::Statement<'_>) -> bool {
    if schema.len() != stmt.column_count() {
        return false;
    }
    schema
        .columns()
        .iter()
        .enumerate()
        .all(|(idx, col)| stmt.column_name(idx).ok() == Some(col.name()))
}

fn resolve_schema(
    stmt: &rusqlite::Statement<'_>,
    sql: &str,
    provided_schema: Option<Arc<ResultSchema>>,
    schema_cache: &mut HashMap<String, Arc<ResultSchema>>,
) -> Arc<ResultSchema> {
    if let Some(schema) = provided_schema
        && schema_matches_stmt(&schema, stmt)
    {
        return schema;
    }
    if let Some(cached) = schema_cache.get(sql)
        && schema_matches_stmt(cached, stmt)
    {
        return Arc::clone(cached);
    }
    let built = build_schema(stmt);
    if schema_cache.len() >= SCHEMA_CACHE_MAX {
        schema_cache.clear();
    }
    schema_cache.insert(sql.to_string(), Arc::clone(&built));
    built
}

fn acquire_recycled_chunk(
    schema: &Arc<ResultSchema>,
    capacity: usize,
    recycle_rx: &std_mpsc::Receiver<ColumnChunk>,
) -> ColumnChunk {
    while let Ok(chunk) = recycle_rx.try_recv() {
        if Arc::ptr_eq(chunk.schema(), schema) {
            return chunk;
        }
    }
    ColumnChunk::with_capacity(Arc::clone(schema), capacity)
}

#[expect(
    clippy::too_many_arguments,
    reason = "worker query handler carries connection, statement context, and chunk recyclers"
)]
fn handle_query(
    conn: &rusqlite::Connection,
    sql: &str,
    params: &ParamVec,
    provided_schema: Option<Arc<ResultSchema>>,
    schema_cache: &mut HashMap<String, Arc<ResultSchema>>,
    single_recycle_tx: &std_mpsc::SyncSender<ColumnChunk>,
    single_recycle_rx: &std_mpsc::Receiver<ColumnChunk>,
    reply: oneshot::Sender<Result<QueryInit>>,
) {
    let invalidates = !schema_cache.contains_key(sql) && may_invalidate_schema(sql);
    if invalidates {
        schema_cache.clear();
        conn.flush_prepared_statement_cache();
        let mut stmt = match conn.prepare(sql) {
            Ok(stmt) => stmt,
            Err(err) => {
                drop(reply.send(Err(map_rusqlite_error(err))));
                return;
            }
        };
        let schema = build_schema(&stmt);
        execute_query_stmt(
            &mut stmt,
            &schema,
            params,
            single_recycle_tx,
            single_recycle_rx,
            reply,
        );
    } else {
        let mut stmt = match conn.prepare_cached(sql) {
            Ok(stmt) => stmt,
            Err(err) => {
                drop(reply.send(Err(map_rusqlite_error(err))));
                return;
            }
        };
        let schema = resolve_schema(&stmt, sql, provided_schema, schema_cache);
        execute_query_stmt(
            &mut stmt,
            &schema,
            params,
            single_recycle_tx,
            single_recycle_rx,
            reply,
        );
    }
}

fn execute_query_stmt(
    stmt: &mut rusqlite::Statement<'_>,
    schema: &Arc<ResultSchema>,
    params: &ParamVec,
    single_recycle_tx: &std_mpsc::SyncSender<ColumnChunk>,
    single_recycle_rx: &std_mpsc::Receiver<ColumnChunk>,
    reply: oneshot::Sender<Result<QueryInit>>,
) {
    let mut rows = match stmt.query(rusqlite::params_from_iter(params.iter())) {
        Ok(rows) => rows,
        Err(err) => {
            drop(reply.send(Err(map_rusqlite_error(err))));
            return;
        }
    };

    let mut first_chunk =
        acquire_recycled_chunk(schema, FIRST_CHUNK_INITIAL_CAP, single_recycle_rx);
    let mut overflow_chunk: Option<ColumnChunk> = None;

    loop {
        match rows.next() {
            Ok(Some(row)) => {
                if first_chunk.row_count() < FIRST_CHUNK_ROWS {
                    if let Err(err) = push_rusqlite_row(row, &mut first_chunk) {
                        drop(reply.send(Err(err)));
                        return;
                    }
                } else {
                    let mut next_chunk =
                        ColumnChunk::with_capacity(Arc::clone(schema), STREAM_CHUNK_ROWS);
                    if let Err(err) = push_rusqlite_row(row, &mut next_chunk) {
                        drop(reply.send(Err(err)));
                        return;
                    }
                    overflow_chunk = Some(next_chunk);
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                drop(reply.send(Err(map_rusqlite_error(err))));
                return;
            }
        }
    }

    let Some(mut chunk) = overflow_chunk else {
        drop(reply.send(Ok(QueryInit::Single {
            chunk: first_chunk,
            recycle_tx: single_recycle_tx.clone(),
        })));
        return;
    };

    let (tx, rx) = mpsc::channel(STREAM_CHANNEL_BOUND);
    let (stream_recycle_tx, stream_recycle_rx) =
        std_mpsc::sync_channel::<ColumnChunk>(STREAM_CHANNEL_BOUND + 2);
    if reply
        .send(Ok(QueryInit::Stream {
            schema: Arc::clone(schema),
            initial: first_chunk,
            rx,
            recycle_tx: stream_recycle_tx,
        }))
        .is_err()
    {
        return;
    }

    loop {
        match rows.next() {
            Ok(Some(row)) => {
                if let Err(err) = push_rusqlite_row(row, &mut chunk) {
                    drop(tx.blocking_send(Err(err)));
                    return;
                }
                if chunk.row_count() >= STREAM_CHUNK_ROWS {
                    let next =
                        acquire_recycled_chunk(schema, STREAM_CHUNK_ROWS, &stream_recycle_rx);
                    let full = std::mem::replace(&mut chunk, next);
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
                drop(tx.blocking_send(Err(map_rusqlite_error(err))));
                return;
            }
        }
    }
}

pub(crate) fn build_schema(stmt: &rusqlite::Statement<'_>) -> Arc<ResultSchema> {
    let columns: Vec<ColumnInfo> = stmt
        .columns()
        .map(|col| {
            let native = col.decl_type().unwrap_or("");
            // Keep logical DataType::Unknown so ColumnBuffer auto-specializes cleanly to each
            // column's actual runtime SQLite storage class (dynamic affinity).
            ColumnInfo::with_type(col.name(), DataType::Unknown, native, None)
        })
        .collect();
    ResultSchema::new(columns)
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used ergonomically as map_err(map_rusqlite_error)"
)]
pub(crate) fn map_rusqlite_error(error: rusqlite::Error) -> Error {
    match &error {
        rusqlite::Error::SqliteFailure(ffi_err, _) => {
            let retryable = matches!(
                ffi_err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            );
            Error::query_with_state(
                error.to_string(),
                Some(ffi_err.extended_code.to_string()),
                retryable,
            )
        }
        _ => Error::io(error.to_string()),
    }
}

fn to_rusqlite_params(params: &[ValueRef<'_>]) -> Result<ParamVec> {
    let mut out = ParamVec::with_capacity(params.len());
    for value in params {
        let converted = match value {
            ValueRef::Null => rusqlite::types::Value::Null,
            ValueRef::Bool(v) => rusqlite::types::Value::Integer(i64::from(*v)),
            ValueRef::I8(v) => rusqlite::types::Value::Integer(i64::from(*v)),
            ValueRef::I16(v) => rusqlite::types::Value::Integer(i64::from(*v)),
            ValueRef::I32(v) => rusqlite::types::Value::Integer(i64::from(*v)),
            ValueRef::I64(v) => rusqlite::types::Value::Integer(*v),
            ValueRef::U8(v) => rusqlite::types::Value::Integer(i64::from(*v)),
            ValueRef::U16(v) => rusqlite::types::Value::Integer(i64::from(*v)),
            ValueRef::U32(v) => rusqlite::types::Value::Integer(i64::from(*v)),
            ValueRef::U64(v) => {
                let signed = i64::try_from(*v).map_err(|error| {
                    Error::conversion(format!(
                        "u64 parameter {v} exceeds SQLite i64::MAX: {error}"
                    ))
                })?;
                rusqlite::types::Value::Integer(signed)
            }
            ValueRef::F32(v) => rusqlite::types::Value::Real(f64::from(*v)),
            ValueRef::F64(v) => rusqlite::types::Value::Real(*v),
            ValueRef::Str(v) | ValueRef::Json(v) => rusqlite::types::Value::Text((*v).to_string()),
            ValueRef::Bytes(v) => rusqlite::types::Value::Blob((*v).to_vec()),
            other => rusqlite::types::Value::Text(other.to_string()),
        };
        out.push(converted);
    }
    Ok(out)
}

#[cfg(test)]
mod test {
    use crate::Driver;
    use rsql_driver::{
        ConnectionExt, Driver as _, ErrorKind, LimitQueryResult, QueryResult, QueryResultExt,
        Result, RowExt, Value,
    };
    use rsql_driver_test_utils::dataset_url;

    const DATABASE_URL: &str = "rusqlite://";

    #[tokio::test]
    async fn test_worker_disconnect_and_dropped_responses() {
        use rsql_driver::TypedConnection;

        // Simulate a worker that accepts requests but loses the response channel.
        let (tx, rx) = super::std_mpsc::channel();
        let mut conn = super::Connection {
            url: DATABASE_URL.to_owned(),
            cmd_tx: Some(tx),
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
        let stmt = rsql_driver::Statement::new("SELECT 1", rsql_driver::ResultSchema::empty());
        assert!(conn.execute_prepared_refs(&stmt, &[]).await.is_err());
        assert!(conn.query_prepared_refs(&stmt, &[]).await.is_err());
        assert!(conn.begin_transaction().await.is_err());
        assert!(conn.reset().await.is_err());
        assert!(conn.is_dirty());
        assert!(conn.close().await.is_err());
        // Retrying close must still join the worker.
        conn.close().await.expect("idempotent close");
        assert!(conn.worker.is_none());

        let (tx, rx) = super::std_mpsc::channel();
        drop(rx);
        conn.cmd_tx = Some(tx);
        assert!(!conn.is_healthy().await);
        assert!(conn.reset().await.is_err());
        conn.close().await.expect("disconnected worker");
    }

    #[tokio::test]
    async fn test_transaction_with_disconnected_worker_marks_connection_dirty() {
        use rsql_driver::{TypedConnection, TypedTransaction};

        for commit in [true, false] {
            let (tx, rx) = super::std_mpsc::channel();
            drop(rx);
            let mut conn = super::Connection {
                url: DATABASE_URL.to_owned(),
                cmd_tx: Some(tx),
                worker: None,
                dirty: false,
            };
            let transaction = super::RusqliteTransaction {
                connection: &mut conn,
                finished: false,
            };
            let result = if commit {
                transaction.commit().await
            } else {
                transaction.rollback().await
            };
            assert!(result.is_err());
            assert!(conn.is_dirty());

            conn.cmd_tx = None;
            conn.dirty = false;
            drop(super::RusqliteTransaction {
                connection: &mut conn,
                finished: false,
            });
            assert!(conn.is_dirty());
        }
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
        let database_url = dataset_url("rusqlite", "users.sqlite3");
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

    /// Reference: <https://www.sqlite.org/datatype3.html>
    #[tokio::test]
    async fn test_table_data_types() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute(
                "CREATE TABLE t1(t TEXT, nu NUMERIC, i INTEGER, r REAL, no BLOB)",
                (),
            )
            .await?;

        let rows = connection
            .execute(
                "INSERT INTO t1 (t, nu, i, r, no) VALUES ('foo', 123, 456, 789.123, x'2a')",
                (),
            )
            .await?;
        assert_eq!(rows, 1);

        let mut query_result = connection
            .query("SELECT t, nu, i, r, no FROM t1", ())
            .await?;
        assert_eq!(
            query_result.schema().column_names().collect::<Vec<_>>(),
            vec!["t", "nu", "i", "r", "no"]
        );
        let row = query_result.next().await?.expect("row");
        assert_eq!(
            row.to_owned_values()?,
            vec![
                Value::String("foo".to_string()),
                Value::I64(123),
                Value::I64(456),
                Value::F64(789.123),
                Value::Bytes(vec![42])
            ]
        );
        assert!(query_result.next().await?.is_none());
        drop(query_result);

        connection.close().await?;
        Ok(())
    }

    async fn test_data_type(sql: &str) -> Result<Option<Value>> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;
        let mut query_result = connection.query(sql, ()).await?;

        assert_eq!(query_result.schema().len(), 1);

        let row = query_result.next().await?.expect("expected row");
        assert_eq!(row.len(), 1);
        let value = Some(row.get_ref(0)?.into_owned());
        assert!(query_result.next().await?.is_none());
        drop(query_result);

        connection.close().await?;
        Ok(value)
    }

    #[tokio::test]
    async fn test_data_type_bytes() -> Result<()> {
        assert_eq!(
            test_data_type("SELECT x'2a'").await?,
            Some(Value::Bytes(vec![42]))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_i64() -> Result<()> {
        assert_eq!(
            test_data_type("SELECT 2147483647").await?,
            Some(Value::I64(2_147_483_647))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_f64() -> Result<()> {
        assert_eq!(
            test_data_type("SELECT 12345.6789").await?,
            Some(Value::F64(12_345.678_9))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_data_type_string() -> Result<()> {
        assert_eq!(
            test_data_type("SELECT 'foo'").await?,
            Some(Value::String("foo".to_string()))
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_execute_with_params() -> Result<()> {
        let driver = Driver;
        let mut connection = driver.connect(DATABASE_URL).await?;

        let _ = connection
            .execute(
                "CREATE TABLE test_params (id INTEGER, name TEXT, score REAL)",
                (),
            )
            .await?;

        let rows = connection
            .execute(
                "INSERT INTO test_params (id, name, score) VALUES (?, ?, ?)",
                (1i64, "Alice", 95.5f64),
            )
            .await?;
        assert_eq!(rows, 1);

        let mut query_result = connection
            .query(
                "SELECT id, name, score FROM test_params WHERE id = ?",
                (1i64,),
            )
            .await?;

        let row = query_result.next().await?.expect("row");
        assert_eq!(
            row.to_owned_values()?,
            vec![
                Value::I64(1),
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

        // Stream > 2000 rows (spans multiple chunks)
        let sql = "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 3000) SELECT x, 'row_' || x AS label FROM cnt";
        let mut result = connection.query(sql, ()).await?;
        let mut count = 0usize;
        let mut last_id = 0i64;
        while let Some(row) = result.next().await? {
            last_id = row.get::<i64>(0)?;
            let label = row.get::<&str>(1)?;
            assert!(label.starts_with("row_"));
            count += 1;
        }
        assert_eq!(count, 3000);
        assert_eq!(last_id, 3000);
        drop(result);

        // An exact chunk boundary must not yield a trailing empty chunk.
        let total = super::FIRST_CHUNK_ROWS + super::STREAM_CHUNK_ROWS;
        let boundary = format!(
            "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < {total}) SELECT x FROM cnt"
        );
        let mut exact = connection.query(&boundary, ()).await?;
        let mut sizes = Vec::new();
        while let Some(batch) = exact.next_batch().await? {
            sizes.push(batch.num_rows());
        }
        assert_eq!(sizes, [super::FIRST_CHUNK_ROWS, super::STREAM_CHUNK_ROWS]);
        drop(exact);

        // Early limit cancellation on large scan + subsequent query works cleanly
        let result = connection.query(sql, ()).await?;
        let mut limited = LimitQueryResult::new(result, 50);
        let mut limited_count = 0usize;
        while limited.next().await?.is_some() {
            limited_count += 1;
        }
        assert_eq!(limited_count, 50);
        assert!(limited.truncated());
        drop(limited);

        let stmt = connection.prepare("SELECT ? + 1 AS res").await?;
        assert_eq!(
            stmt.schema().column_names().collect::<Vec<_>>(),
            vec!["res"]
        );
        let mut res = connection.query_prepared(&stmt, (41i64,)).await?;
        let row = res.next().await?.expect("row");
        assert_eq!(row.get::<i64>(0)?, 42);
        drop(res);

        connection.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_prepared_batch_metadata_and_dialect() -> Result<()> {
        use super::*;
        use rsql_driver::Driver as DynDriverTrait;
        use sqlparser::parser::Parser;

        let driver = Driver;
        assert_eq!(TypedDriver::identifier(&driver), "rusqlite");
        assert_eq!(DynDriverTrait::identifier(&driver), "rusqlite");
        assert_eq!(format!("{driver:?}"), "Driver");

        assert!(TypedDriver::connect(&driver, "not a url").await.is_err());
        assert!(
            TypedDriver::connect(&driver, "rusqlite:///nonexistent_rsql_dir_xyz/test.db")
                .await
                .is_err()
        );

        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        assert!(format!("{conn:?}").contains("Connection"));
        assert!(conn.is_healthy().await);

        let _ = conn
            .execute_batch(
                "CREATE TABLE parents (id INTEGER PRIMARY KEY, name TEXT DEFAULT 'p');
                 CREATE TABLE children (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parents(id), tag TEXT);
                 CREATE INDEX idx_children_tag ON children (parent_id, tag);
                 CREATE VIEW parent_view AS SELECT id, name FROM parents;",
            )
            .await?;

        let insert_stmt = conn
            .prepare("INSERT INTO parents (id, name) VALUES (?, ?)")
            .await?;
        let inserted = conn
            .execute_prepared_refs(&insert_stmt, &[ValueRef::I64(1), ValueRef::Str("Alice")])
            .await?;
        assert_eq!(inserted, 1);

        let select_stmt = conn
            .prepare("SELECT id, name FROM parents WHERE id = ?")
            .await?;
        let mut qr = conn
            .query_prepared_refs(&select_stmt, &[ValueRef::I64(1)])
            .await?;
        assert!(format!("{qr:?}").contains("RusqliteQueryResult"));
        assert!(qr.next().await?.is_some());
        drop(qr);

        let uncached_stmt = Statement::new("SELECT id, name FROM parents", ResultSchema::empty());
        let mut qr = conn.query_prepared_refs(&uncached_stmt, &[]).await?;
        let mut batch_rows = 0usize;
        while let Some(batch) = qr.next_batch().await? {
            batch_rows += batch.num_rows();
        }
        assert_eq!(batch_rows, 1);
        drop(qr);

        let big_sql = "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 200) SELECT x, CASE WHEN x % 2 = 0 THEN NULL ELSE 'v' END AS v FROM cnt";
        let big_stmt = conn.prepare(big_sql).await?;
        let mut big_qr = conn.query_prepared_refs(&big_stmt, &[]).await?;
        assert_eq!(big_qr.schema().len(), 2);
        let mut total = 0usize;
        while let Some(batch) = big_qr.next_batch().await? {
            total += batch.num_rows();
        }
        assert_eq!(total, 200);
        drop(big_qr);

        let metadata = conn.metadata().await?;
        let schema = metadata
            .current_catalog()
            .and_then(rsql_driver::Catalog::current_schema);
        assert!(schema.is_some());
        let schema = schema.expect("expected schema");
        assert!(schema.get("parents").is_some());
        assert!(schema.get("children").is_some());
        assert!(schema.get_view("parent_view").is_some());

        let dialect = conn.dialect();
        for (sql, expected) in [
            ("SELECT 1", StatementMetadata::Query),
            (
                "INSERT INTO parents VALUES (2, 'b')",
                StatementMetadata::DML,
            ),
            ("CREATE TABLE t2 (id INT)", StatementMetadata::DDL),
            (
                "CREATE VIRTUAL TABLE vt USING fts5(content)",
                StatementMetadata::DDL,
            ),
            ("ATTACH DATABASE ':memory:' AS aux", StatementMetadata::DDL),
            ("PRAGMA table_list", StatementMetadata::Query),
            ("PRAGMA foreign_keys = 1", StatementMetadata::Unknown),
        ] {
            let stmts = Parser::parse_sql(dialect.as_ref(), sql).unwrap_or_default();
            let stmt = stmts.first().expect("expected stmt");
            assert_eq!(conn.match_statement(stmt), expected, "sql: {sql}");
        }

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_cache_eviction_errors_params_and_close() -> Result<()> {
        use super::*;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;

        for i in 0..260 {
            let sql = format!("SELECT {i} AS c{i}");
            let _ = conn.prepare(&sql).await?;
        }
        for i in 260..525 {
            let sql = format!("SELECT {i} AS q{i}");
            let mut qr = conn.query_refs(&sql, &[]).await?;
            let _ = qr.next().await?;
        }

        assert!(conn.execute_refs("INVALID SQL", &[]).await.is_err());
        assert!(conn.execute_batch("INVALID SQL").await.is_err());
        assert!(conn.prepare("INVALID SQL").await.is_err());
        assert!(conn.query_refs("INVALID SQL", &[]).await.is_err());
        assert!(
            conn.query_refs("SELECT json('invalid')", &[])
                .await
                .is_err()
        );

        let stream_err_sql = "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 300) SELECT CASE WHEN x = 200 THEN json('bad') ELSE x END FROM cnt";
        let mut err_qr = conn.query_refs(stream_err_sql, &[]).await?;
        while let Ok(row) = err_qr.next().await {
            assert!(row.is_some(), "expected stream error before EOF");
        }
        drop(err_qr);

        let bytes = [1u8, 2, 3];
        let arr = [Value::I32(1)];
        let all_params = to_rusqlite_params(&[
            ValueRef::Null,
            ValueRef::Bool(true),
            ValueRef::I8(-1),
            ValueRef::I16(-2),
            ValueRef::I32(-3),
            ValueRef::I64(-4),
            ValueRef::I128(-5),
            ValueRef::U8(1),
            ValueRef::U16(2),
            ValueRef::U32(3),
            ValueRef::U64(4),
            ValueRef::U128(5),
            ValueRef::F32(1.5),
            ValueRef::F64(2.5),
            ValueRef::Str("hi"),
            ValueRef::Json(r#"{"k":1}"#),
            ValueRef::Bytes(&bytes),
            ValueRef::Array(&arr),
        ])?;
        assert_eq!(all_params.len(), 18);
        assert!(matches!(
            to_rusqlite_params(&[ValueRef::U64(u64::MAX)]).map_err(Error::into_kind),
            Err(ErrorKind::ConversionError(_))
        ));

        conn.close().await?;
        conn.close().await?;
        assert!(!conn.is_healthy().await);
        assert!(conn.execute_refs("SELECT 1", &[]).await.is_err());
        assert!(conn.query_refs("SELECT 1", &[]).await.is_err());
        assert!(conn.prepare("SELECT 1").await.is_err());
        assert!(conn.execute_batch("SELECT 1").await.is_err());

        let unclosed = TypedDriver::connect(&driver, DATABASE_URL).await?;
        drop(unclosed);

        Ok(())
    }

    #[test]
    fn test_map_rusqlite_error_variants() {
        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::DatabaseBusy,
                extended_code: 5,
            },
            None,
        );
        let mapped = super::map_rusqlite_error(busy);
        assert!(mapped.is_retryable());
        assert_eq!(mapped.sqlstate(), Some("5"));

        let locked = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::DatabaseLocked,
                extended_code: 6,
            },
            None,
        );
        assert!(super::map_rusqlite_error(locked).is_retryable());

        let constraint = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error {
                code: rusqlite::ErrorCode::ConstraintViolation,
                extended_code: 19,
            },
            None,
        );
        let mapped = super::map_rusqlite_error(constraint);
        assert!(!mapped.is_retryable());
        assert_eq!(mapped.sqlstate(), Some("19"));

        let other = rusqlite::Error::QueryReturnedNoRows;
        assert!(matches!(
            super::map_rusqlite_error(other).kind(),
            ErrorKind::IoError(_)
        ));
    }

    #[tokio::test]
    async fn test_native_transaction_savepoint_drop_rollback_and_pool_hygiene() -> Result<()> {
        use rsql_driver::{
            Pool, PoolConfig, Row, TransactionExt, TypedConnection, TypedConnectionExt,
            TypedTransaction, TypedTransactionExt,
        };

        let pool = Pool::new(
            Driver,
            DATABASE_URL,
            PoolConfig {
                max_connections: 1,
                ..Default::default()
            },
        );

        let mut conn = pool.get().await?;
        let _ = conn
            .execute(
                "CREATE TABLE tx_items (id INTEGER PRIMARY KEY, name TEXT)",
                (),
            )
            .await?;

        // Commit + savepoint via TypedTransaction
        let mut tx = conn.begin_transaction().await?;
        assert!(format!("{tx:?}").contains("RusqliteTransaction"));
        let stmt = tx
            .prepare("INSERT INTO tx_items (id, name) VALUES (?, ?)")
            .await?;
        assert_eq!(tx.execute_prepared(&stmt, (1i64, "committed")).await?, 1);
        let sel_stmt = tx.prepare("SELECT name FROM tx_items WHERE id = ?").await?;
        let mut pqr = tx.query_prepared(&sel_stmt, (1i64,)).await?;
        assert_eq!(
            pqr.next().await?.expect("row").get_str(0)?,
            Some("committed")
        );
        drop(pqr);
        tx.savepoint("sp1").await?;
        let _ = tx
            .execute(
                "INSERT INTO tx_items (id, name) VALUES (?, ?)",
                (2i64, "sp"),
            )
            .await?;
        tx.rollback_to_savepoint("sp1").await?;
        tx.release_savepoint("sp1").await?;
        let count: (i64,) = tx.query_one_as("SELECT COUNT(*) FROM tx_items", ()).await?;
        assert_eq!(count, (1,));
        tx.commit().await?;
        assert!(!conn.is_dirty());

        // Commit/rollback error paths (when SQL ended transaction early) mark dirty
        let mut tx_err = conn.begin_transaction().await?;
        let _ = tx_err.execute("ROLLBACK", ()).await?;
        assert!(tx_err.commit().await.is_err());
        assert!(conn.is_dirty());
        conn.reset().await?;
        assert!(!conn.is_dirty());

        // Rollback when already out of transaction is idempotent; mark_dirty + reset clears dirty
        let mut tx_rb_noop = conn.begin_transaction().await?;
        let _ = tx_rb_noop.execute("ROLLBACK", ()).await?;
        tx_rb_noop.rollback().await?;
        conn.mark_dirty();
        assert!(conn.is_dirty());
        conn.reset().await?;
        assert!(!conn.is_dirty());

        // Explicit rollback via dyn Transaction
        let mut dtx = conn.begin().await?;
        let _ = dtx
            .execute(
                "INSERT INTO tx_items (id, name) VALUES (?, ?)",
                (3i64, "rolled_back"),
            )
            .await?;
        dtx.rollback().await?;
        assert!(!conn.is_dirty());

        // Drop uncommitted transaction -> dirty + immediate rollback queued -> pool reset
        let mut dropped_tx = conn.begin_transaction().await?;
        let _ = dropped_tx
            .execute(
                "INSERT INTO tx_items (id, name) VALUES (?, ?)",
                (4i64, "uncommitted"),
            )
            .await?;
        drop(dropped_tx);
        assert!(conn.is_dirty());
        drop(conn);

        let mut conn2 = pool.get().await?;
        assert!(!conn2.is_dirty());
        let rows: Vec<(i64, String)> = conn2
            .query_as("SELECT id, name FROM tx_items ORDER BY id", ())
            .await?;
        assert_eq!(rows, vec![(1, "committed".to_string())]);
        drop(conn2);
        pool.close_idle().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_rollback_and_query_ddl_cache_invalidation() -> Result<()> {
        use super::*;
        use rsql_driver::Row;

        let driver = Driver;
        let mut conn = TypedDriver::connect(&driver, DATABASE_URL).await?;
        let _ = conn
            .execute_batch(
                "CREATE TABLE rb_t (a INTEGER);
                 INSERT INTO rb_t VALUES (1);",
            )
            .await?;

        // 1. Transactional ALTER TABLE + prepare + ROLLBACK invalidates cached schema.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn
            .execute_refs("ALTER TABLE rb_t ADD COLUMN extra TEXT DEFAULT 'tmp'", &[])
            .await?;
        assert_eq!(conn.prepare("SELECT * FROM rb_t").await?.schema().len(), 2);
        let _ = conn.execute_refs("ROLLBACK", &[]).await?;

        let mut qr = conn.query_refs("SELECT * FROM rb_t", &[]).await?;
        assert_eq!(qr.schema().column_names().collect::<Vec<_>>(), vec!["a"]);
        let row = qr.next().await?.expect("row after rollback");
        assert_eq!(row.to_owned_values()?, vec![Value::I64(1)]);
        drop(qr);

        // 2. ROLLBACK TO SAVEPOINT invalidates cached schema.
        let _ = conn.execute_refs("BEGIN", &[]).await?;
        let _ = conn.execute_refs("SAVEPOINT sp1", &[]).await?;
        let _ = conn
            .execute_refs("ALTER TABLE rb_t ADD COLUMN sp_col TEXT", &[])
            .await?;
        assert_eq!(conn.prepare("SELECT * FROM rb_t").await?.schema().len(), 2);
        let _ = conn.execute_refs("ROLLBACK TO SAVEPOINT sp1", &[]).await?;
        let after_sp = conn.query_refs("SELECT * FROM rb_t", &[]).await?;
        assert_eq!(after_sp.schema().len(), 1);
        drop(after_sp);
        let _ = conn.execute_refs("COMMIT", &[]).await?;

        // 3. ALTER TABLE executed via query_refs invalidates cached schema.
        assert_eq!(conn.prepare("SELECT * FROM rb_t").await?.schema().len(), 1);
        let mut ddl_qr = conn
            .query_refs("ALTER TABLE rb_t ADD COLUMN b TEXT DEFAULT 'added'", &[])
            .await?;
        assert!(ddl_qr.next().await?.is_none());
        drop(ddl_qr);

        let mut after_ddl_q = conn.query_refs("SELECT * FROM rb_t", &[]).await?;
        assert_eq!(
            after_ddl_q.schema().column_names().collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        let r = after_ddl_q.next().await?.expect("row after query ddl");
        assert_eq!(
            r.to_owned_values()?,
            vec![Value::I64(1), Value::String("added".to_string())]
        );
        drop(after_ddl_q);

        // 4. Prepared DDL executed via query_prepared_refs invalidates cache.
        let alter_stmt = conn
            .prepare("ALTER TABLE rb_t ADD COLUMN c TEXT DEFAULT 'prep'")
            .await?;
        let mut prep_ddl = conn.query_prepared_refs(&alter_stmt, &[]).await?;
        assert!(prep_ddl.next().await?.is_none());
        drop(prep_ddl);
        assert_eq!(conn.prepare("SELECT * FROM rb_t").await?.schema().len(), 3);

        conn.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn test_interrupted_worker_startup() {
        use super::{Connection, Url, oneshot, run_worker, std_mpsc};
        let (commands, receiver) = std_mpsc::channel();
        let (ready, startup) = oneshot::channel();
        let worker = std::thread::spawn(move || drop(ready));
        let err = Connection::finish_startup(DATABASE_URL, commands, worker, startup)
            .await
            .expect_err("missing startup response");
        assert!(matches!(err.kind(), ErrorKind::Connection(_)));

        let (ready, startup) = oneshot::channel();
        drop(startup);
        let parsed = Url::parse(DATABASE_URL).expect("valid rusqlite URL");
        run_worker(&parsed, ready, &receiver);
    }

    #[tokio::test]
    async fn test_lost_transaction_response_marks_connection_dirty() {
        use rsql_driver::{TypedConnection, TypedTransaction};
        for commit in [true, false] {
            let (tx, rx) = super::std_mpsc::channel();
            let mut conn = super::Connection {
                url: DATABASE_URL.to_owned(),
                cmd_tx: Some(tx),
                worker: Some(std::thread::spawn(move || drop(rx.recv()))),
                dirty: false,
            };
            let transaction = super::RusqliteTransaction {
                connection: &mut conn,
                finished: false,
            };
            let result = if commit {
                transaction.commit().await
            } else {
                transaction.rollback().await
            };
            assert!(matches!(
                result.map_err(rsql_driver::Error::into_kind),
                Err(ErrorKind::Connection(_))
            ));
            assert!(conn.is_dirty());
        }
    }

    #[tokio::test]
    async fn test_query_binding_and_invalid_utf8_at_chunk_boundaries() -> Result<()> {
        let mut conn = Driver.connect(DATABASE_URL).await?;
        assert!(conn.query("SELECT ?, ?", (1i32,)).await.is_err());
        for bad_row in [1, 129, 130] {
            let sql = format!(
                "WITH RECURSIVE t(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM t WHERE n<131)
                 SELECT CASE WHEN n={bad_row} THEN CAST(x'FF' AS TEXT) ELSE 'valid' END FROM t"
            );
            let result = conn.query(&sql, ()).await;
            if bad_row <= 129 {
                assert!(matches!(result, Err(e) if matches!(e.kind(), ErrorKind::Decode(_))));
            } else {
                let mut rows = result?;
                assert_eq!(
                    rows.next_batch().await?.expect("first batch").num_rows(),
                    128
                );
                assert!(rows.next_batch().await.is_err());
            }
        }
        Ok(())
    }

    #[test]
    fn cancelled_query_drops_the_initial_stream() {
        use super::*;
        let db = rusqlite::Connection::open_in_memory().unwrap();
        let (recycle, recycled) = std_mpsc::sync_channel(1);
        let (reply, abandoned) = oneshot::channel();
        drop(abandoned);
        let mut cache = HashMap::new();
        let sql = "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < 10000) SELECT n FROM t";
        handle_query(
            &db,
            sql,
            &ParamVec::new(),
            None,
            &mut cache,
            &recycle,
            &recycled,
            reply,
        );
        assert!(cache.contains_key(sql));
        assert!(db.is_autocommit());
    }

    #[tokio::test]
    async fn test_rusqlite_transaction_cancellation_and_channel_drop_mark_dirty() -> Result<()> {
        use super::*;

        fn poll_once_pending<F: Future>(fut: F) {
            let mut fut = std::pin::pin!(fut);
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            assert!(fut.as_mut().poll(&mut cx).is_pending());
        }

        // 1. Mid-await cancellation of commit() and rollback() leaves connection dirty and queues RollbackNoReply
        let (cmd_tx, cmd_rx) = std_mpsc::channel::<WorkerCommand>();
        let mut conn = Connection {
            url: "rusqlite://user:supersecret@memory?password=hidden".to_string(),
            cmd_tx: Some(cmd_tx),
            worker: None,
            dirty: false,
        };
        let debug_str = format!("{conn:?}");
        assert!(!debug_str.contains("supersecret"));
        assert!(!debug_str.contains("hidden"));

        let tx = RusqliteTransaction {
            connection: &mut conn,
            finished: false,
        };
        poll_once_pending(tx.commit());
        assert!(conn.is_dirty());
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(WorkerCommand::Commit { .. })
        ));
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(WorkerCommand::RollbackNoReply)
        ));

        conn.dirty = false;
        let tx = RusqliteTransaction {
            connection: &mut conn,
            finished: false,
        };
        poll_once_pending(tx.rollback());
        assert!(conn.is_dirty());
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(WorkerCommand::Rollback { .. })
        ));
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(WorkerCommand::RollbackNoReply)
        ));

        // 2. Worker dropping reply sender during commit() and rollback() marks connection dirty
        conn.dirty = false;
        let tx = RusqliteTransaction {
            connection: &mut conn,
            finished: false,
        };
        let commit_err = {
            let mut fut = std::pin::pin!(tx.commit());
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            let cmd = cmd_rx.try_recv().expect("commit cmd");
            drop(cmd);
            fut.await
        };
        assert!(commit_err.is_err());
        assert!(conn.is_dirty());
        drop(cmd_rx.try_recv());

        conn.dirty = false;
        let tx = RusqliteTransaction {
            connection: &mut conn,
            finished: false,
        };
        let rollback_err = {
            let mut fut = std::pin::pin!(tx.rollback());
            let waker = std::task::Waker::noop();
            let mut cx = std::task::Context::from_waker(waker);
            assert!(fut.as_mut().poll(&mut cx).is_pending());
            let cmd = cmd_rx.try_recv().expect("rollback cmd");
            drop(cmd);
            fut.await
        };
        assert!(rollback_err.is_err());
        assert!(conn.is_dirty());
        Ok(())
    }

    #[tokio::test]
    async fn test_rusqlite_url_open_options() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "rsql_rusqlite_opts_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir)?;
        let db_path = dir.join("test.sqlite");
        let base_url = rsql_driver::file_path_to_url("rusqlite", &db_path, "");

        // mode=rw on missing file fails
        assert!(
            Driver
                .connect(&format!("{base_url}?mode=rw"))
                .await
                .is_err()
        );

        // Create database with default rwc mode
        let mut writer_conn = Driver.connect(&base_url).await?;
        let _ = writer_conn
            .execute("CREATE TABLE items (id INTEGER)", ())
            .await?;
        let _ = writer_conn
            .execute("INSERT INTO items VALUES (1)", ())
            .await?;
        writer_conn.close().await?;

        // mode=ro allows reading and rejects writes
        let mut readonly_conn = Driver.connect(&format!("{base_url}?mode=ro")).await?;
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

        // mode=memory opens in-memory even when path is present
        let mut mem_conn = Driver.connect(&format!("{base_url}?mode=memory")).await?;
        assert!(mem_conn.query("SELECT * FROM items", ()).await.is_err());
        mem_conn.close().await?;

        // Invalid mode/cache/immutable rejected
        assert!(
            Driver
                .connect(&format!("{base_url}?mode=invalid"))
                .await
                .is_err()
        );
        assert!(
            Driver
                .connect(&format!("{base_url}?cache=invalid"))
                .await
                .is_err()
        );
        assert!(
            Driver
                .connect(&format!("{base_url}?immutable=maybe"))
                .await
                .is_err()
        );

        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    #[tokio::test]
    async fn test_rusqlite_rejects_unknown_params_immutable_uri_and_named_memory_dbs() -> Result<()>
    {
        // Unknown query parameter must be rejected (MEDIUM-14)
        assert!(Driver.connect("rusqlite://?read_only=true").await.is_err());
        assert!(Driver.connect("rusqlite://?unknown_opt=1").await.is_err());

        // Relative path with encoded '?' and '#' must not inject SQLite URI parameters (HIGH-2)
        let encoded = super::encode_sqlite_uri_path(std::path::Path::new("db?mode=rwc#x.sqlite"));
        assert_eq!(encoded, "db%3Fmode=rwc%23x.sqlite");
        assert!(
            Driver
                .connect("rusqlite://db%3Fmode=rwc%23nonexistent.sqlite?immutable=true")
                .await
                .is_err()
        );

        // Named shared-cache in-memory databases must not collide (MEDIUM-13)
        let mut db1_a = Driver
            .connect("rusqlite:///rusqlite_named_db1?mode=memory&cache=shared")
            .await?;
        let mut db1_b = Driver
            .connect("rusqlite:///rusqlite_named_db1?mode=memory&cache=shared")
            .await?;
        let mut db2 = Driver
            .connect("rusqlite:///rusqlite_named_db2?mode=memory&cache=shared")
            .await?;

        let _ = db1_a.execute("CREATE TABLE t (v INT)", ()).await?;
        let _ = db1_a.execute("INSERT INTO t VALUES (7)", ()).await?;
        let val: (i64,) = db1_b.query_one_as("SELECT v FROM t", ()).await?;
        assert_eq!(val, (7,));
        assert!(db2.query("SELECT v FROM t", ()).await.is_err());

        db1_a.close().await?;
        db1_b.close().await?;
        db2.close().await?;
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
