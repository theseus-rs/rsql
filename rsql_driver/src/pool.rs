use crate::connection::{BoxFuture, Connection, TypedConnection};
use crate::driver::{Driver, TypedDriver};
use crate::driver_manager::DriverManager;
use crate::error::{Error, Result};
use std::collections::VecDeque;
use std::fmt::{self, Debug};
use std::future::Future;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

#[cfg(not(target_family = "wasm"))]
use std::time::Instant;

/// Configuration for [`Pool`] and [`DynPool`].
#[derive(Clone, Debug)]
pub struct PoolConfig {
    /// Maximum number of concurrent physical connections managed by the pool.
    pub max_connections: usize,
    /// Maximum total duration to acquire a connection, including waiting for a permit,
    /// optional health probing, establishing a new connection, and running `after_connect`.
    /// Returns [`ErrorKind::PoolTimeout`](crate::ErrorKind::PoolTimeout) on expiry.
    pub acquire_timeout: Duration,
    /// Optional idle duration after which an unused connection is recycled.
    pub idle_timeout: Option<Duration>,
    /// Optional maximum lifetime of a physical connection.
    pub max_lifetime: Option<Duration>,
    /// Optional interval for background reaping of expired idle connections.
    ///
    /// Set to `None` to disable background reaping (expired connections are still evicted lazily
    /// on checkout or via [`Pool::reap_idle`] / [`DynPool::reap_idle`]).
    pub reap_interval: Option<Duration>,
    /// Whether to probe `is_healthy()` before handing out an idle connection.
    pub test_before_acquire: bool,
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            max_connections: 16,
            acquire_timeout: Duration::from_secs(30),
            idle_timeout: Some(Duration::from_mins(10)),
            max_lifetime: Some(Duration::from_mins(30)),
            reap_interval: Some(Duration::from_mins(1)),
            test_before_acquire: false,
        }
    }
}

/// Runtime pool utilization snapshot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PoolStats {
    /// Configured maximum connections.
    pub max_connections: usize,
    /// Currently idle connections waiting in the pool.
    pub idle: usize,
    /// Currently checked-out (active) connections.
    pub active: usize,
}

/// Lifecycle contract for connections managed by [`Pool`] and [`DynPool`].
///
/// Implemented for both concrete [`TypedConnection`]s and `Box<dyn Connection>` so
/// [`PooledConnection::drop`] can detect dirty connections, attempt async rollback/cleanup, or
/// evict unrecoverable connections before returning them to the pool.
pub trait PoolableConnection: Debug + Send + 'static {
    /// Returns `true` if the connection has uncommitted/aborted transaction state or unrecovered
    /// transport/protocol errors.
    fn pool_is_dirty(&self) -> bool;

    /// Synchronously marks this connection as dirty.
    fn pool_mark_dirty(&mut self);

    /// Attempts to reset/clean up a dirty connection (e.g., rolling back an uncommitted
    /// transaction and verifying liveness).
    fn pool_reset(&mut self) -> BoxFuture<'_, Result<()>>;

    /// Lightweight liveness probe.
    fn pool_is_healthy(&mut self) -> BoxFuture<'_, bool>;

    /// Closes the connection and releases resources.
    fn pool_close(&mut self) -> BoxFuture<'_, Result<()>>;
}

impl<C: TypedConnection + 'static> PoolableConnection for C {
    fn pool_is_dirty(&self) -> bool {
        TypedConnection::is_dirty(self)
    }

    fn pool_mark_dirty(&mut self) {
        TypedConnection::mark_dirty(self);
    }

    fn pool_reset(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(TypedConnection::reset(self))
    }

    fn pool_is_healthy(&mut self) -> BoxFuture<'_, bool> {
        Box::pin(TypedConnection::is_healthy(self))
    }

    fn pool_close(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(TypedConnection::close(self))
    }
}

impl PoolableConnection for Box<dyn Connection> {
    fn pool_is_dirty(&self) -> bool {
        Connection::is_dirty(self.as_ref())
    }

    fn pool_mark_dirty(&mut self) {
        Connection::mark_dirty(self.as_mut());
    }

    fn pool_reset(&mut self) -> BoxFuture<'_, Result<()>> {
        Connection::reset(self.as_mut())
    }

    fn pool_is_healthy(&mut self) -> BoxFuture<'_, bool> {
        Connection::is_healthy(self.as_mut())
    }

    fn pool_close(&mut self) -> BoxFuture<'_, Result<()>> {
        Connection::close(self.as_mut())
    }
}

trait HookTargetConnection: PoolableConnection {
    type HookTarget: ?Sized;

    fn as_hook_target(&mut self) -> &mut Self::HookTarget;
}

impl<C: TypedConnection + 'static> HookTargetConnection for C {
    type HookTarget = Self;

    fn as_hook_target(&mut self) -> &mut Self::HookTarget {
        self
    }
}

impl HookTargetConnection for Box<dyn Connection> {
    type HookTarget = dyn Connection + 'static;

    fn as_hook_target(&mut self) -> &mut Self::HookTarget {
        &mut **self
    }
}

type AfterConnectFn<C> = dyn for<'a> Fn(&'a mut C) -> BoxFuture<'a, Result<()>> + Send + Sync;

struct AfterConnect<C: ?Sized>(Arc<AfterConnectFn<C>>);

impl<C: ?Sized> Clone for AfterConnect<C> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<C: ?Sized> Debug for AfterConnect<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AfterConnect(..)")
    }
}

#[derive(Debug)]
struct IdleEntry<C> {
    conn: C,
    #[cfg(not(target_family = "wasm"))]
    created_at: Instant,
    #[cfg(not(target_family = "wasm"))]
    last_used: Instant,
}

impl<C> IdleEntry<C> {
    fn new(conn: C) -> Self {
        #[cfg(not(target_family = "wasm"))]
        let now = Instant::now();
        Self {
            conn,
            #[cfg(not(target_family = "wasm"))]
            created_at: now,
            #[cfg(not(target_family = "wasm"))]
            last_used: now,
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn touch(&mut self) {
        self.last_used = Instant::now();
    }

    #[cfg(target_family = "wasm")]
    const fn touch(&mut self) {}

    #[cfg(not(target_family = "wasm"))]
    fn is_max_lifetime_expired(&self, config: &PoolConfig) -> bool {
        config.max_lifetime.is_some_and(|max_lifetime| {
            Instant::now().duration_since(self.created_at) > max_lifetime
        })
    }

    #[cfg(target_family = "wasm")]
    const fn is_max_lifetime_expired(&self, _config: &PoolConfig) -> bool {
        false
    }

    #[cfg(not(target_family = "wasm"))]
    fn is_expired(&self, config: &PoolConfig) -> bool {
        let now = Instant::now();
        if let Some(idle_timeout) = config.idle_timeout
            && now.duration_since(self.last_used) > idle_timeout
        {
            return true;
        }
        if let Some(max_lifetime) = config.max_lifetime
            && now.duration_since(self.created_at) > max_lifetime
        {
            return true;
        }
        false
    }

    #[cfg(target_family = "wasm")]
    const fn is_expired(&self, _config: &PoolConfig) -> bool {
        false
    }
}

#[derive(Debug)]
struct PoolState<C> {
    idle: VecDeque<IdleEntry<C>>,
    closing: Vec<IdleEntry<C>>,
}

#[derive(Debug)]
struct PoolInner<C> {
    config: PoolConfig,
    semaphore: Arc<Semaphore>,
    state: Mutex<PoolState<C>>,
    active_count: AtomicUsize,
    closed: AtomicBool,
    close_notify: Notify,
    #[cfg(not(target_family = "wasm"))]
    reaper_started: AtomicBool,
    #[cfg(not(target_family = "wasm"))]
    reaper_shutdown: Arc<Notify>,
}

impl<C> Drop for PoolInner<C> {
    fn drop(&mut self) {
        #[cfg(not(target_family = "wasm"))]
        self.reaper_shutdown.notify_waiters();
    }
}

impl<C> PoolInner<C> {
    fn new(config: PoolConfig) -> Self {
        let permits = config.max_connections.max(1);
        Self {
            config,
            semaphore: Arc::new(Semaphore::new(permits)),
            state: Mutex::new(PoolState {
                idle: VecDeque::with_capacity(permits),
                closing: Vec::new(),
            }),
            active_count: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            close_notify: Notify::new(),
            #[cfg(not(target_family = "wasm"))]
            reaper_started: AtomicBool::new(false),
            #[cfg(not(target_family = "wasm"))]
            reaper_shutdown: Arc::new(Notify::new()),
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    fn pop_idle(&self) -> Option<IdleEntry<C>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.idle.pop_front()
    }

    fn return_entry(&self, mut entry: IdleEntry<C>) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.closed.load(Ordering::Acquire) {
            state.closing.push(entry);
            return;
        }
        // Only check max_lifetime on return; the connection was actively used, not idle.
        if entry.is_max_lifetime_expired(&self.config) {
            return;
        }
        entry.touch();
        let max_connections = self.config.max_connections.max(1);
        if state.idle.len() < max_connections {
            state.idle.push_back(entry);
        }
    }

    fn drain_idle(&self) -> Vec<IdleEntry<C>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.idle.drain(..).collect()
    }

    fn drain_expired_idle(&self) -> Vec<IdleEntry<C>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut expired = Vec::new();
        let mut remaining = state.idle.len();
        while remaining > 0
            && let Some(entry) = state.idle.pop_front()
        {
            remaining -= 1;
            if entry.is_expired(&self.config) {
                expired.push(entry);
            } else {
                state.idle.push_back(entry);
            }
        }
        drop(state);
        expired
    }

    fn stats(&self) -> PoolStats {
        let max_connections = self.config.max_connections.max(1);
        let active = self.active_count.load(Ordering::Acquire);
        let idle = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .idle
            .len();
        PoolStats {
            max_connections,
            idle,
            active,
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn ensure_reaper_started(self: &Arc<Self>)
    where
        C: PoolableConnection,
    {
        let Some(interval) = self.config.reap_interval else {
            return;
        };
        if interval.is_zero()
            || (self.config.idle_timeout.is_none() && self.config.max_lifetime.is_none())
            || self.is_closed()
        {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if self
            .reaper_started
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let weak = Arc::downgrade(self);
        let shutdown = Arc::clone(&self.reaper_shutdown);
        drop(handle.spawn(async move {
            while let Some(inner) = wait_for_reap_or_shutdown(&shutdown, &weak, interval).await {
                let _reaped = inner.reap_idle().await;
            }
        }));
    }

    #[cfg(target_family = "wasm")]
    const fn ensure_reaper_started(self: &Arc<Self>) {}

    async fn reap_idle(&self) -> usize
    where
        C: PoolableConnection,
    {
        let expired = self.drain_expired_idle();
        let count = expired.len();
        for mut entry in expired {
            drop(entry.conn.pool_close().await);
        }
        count
    }

    async fn close_idle(&self)
    where
        C: PoolableConnection,
    {
        let drained = self.drain_idle();
        for mut entry in drained {
            drop(entry.conn.pool_close().await);
        }
    }

    async fn close(&self)
    where
        C: PoolableConnection,
    {
        self.closed.store(true, Ordering::SeqCst);
        self.semaphore.close();
        #[cfg(not(target_family = "wasm"))]
        self.reaper_shutdown.notify_waiters();

        loop {
            let mut notified = std::pin::pin!(self.close_notify.notified());
            notified.as_mut().enable();

            let (drained, active) = {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut drained = Vec::with_capacity(state.idle.len() + state.closing.len());
                drained.extend(state.idle.drain(..));
                drained.append(&mut state.closing);
                drop(state);
                let active = self.active_count.load(Ordering::SeqCst);
                (drained, active)
            };

            if !drained.is_empty() {
                for mut entry in drained {
                    drop(entry.conn.pool_close().await);
                }
                continue;
            }

            if active == 0 {
                break;
            }

            notified.await;
        }
    }
}

#[derive(Debug)]
struct ActivePermit<C> {
    pool: Arc<PoolInner<C>>,
    _permit: OwnedSemaphorePermit,
}

impl<C> ActivePermit<C> {
    fn new(pool: Arc<PoolInner<C>>, permit: OwnedSemaphorePermit) -> Self {
        pool.active_count.fetch_add(1, Ordering::SeqCst);
        Self {
            pool,
            _permit: permit,
        }
    }
}

impl<C> Drop for ActivePermit<C> {
    fn drop(&mut self) {
        self.pool.active_count.fetch_sub(1, Ordering::SeqCst);
        if self.pool.closed.load(Ordering::SeqCst) {
            self.pool.close_notify.notify_waiters();
        }
    }
}

/// Checked-out connection guard returned by [`Pool::get`] or [`DynPool::get`].
///
/// Automatically returns clean connections to the pool on [`Drop`] unless [`Self::discard`] is
/// called. If the connection is dirty (for example, an uncommitted [`Transaction`](crate::Transaction)
/// was dropped or a query was cancelled mid-flight), [`Drop`] never puts it straight back into the
/// idle queue: it spawns an async cleanup task (holding the pool permit until cleanup finishes)
/// that runs [`pool_reset`](PoolableConnection::pool_reset) and evicts/closes the connection if
/// cleanup fails, or evicts immediately when no Tokio runtime handle is available.
///
/// Preserves each connection's prepared statement cache across checkouts.
#[derive(Debug)]
pub struct PooledConnection<C: PoolableConnection> {
    entry: Option<IdleEntry<C>>,
    pool: Arc<PoolInner<C>>,
    active_permit: Option<ActivePermit<C>>,
}

impl<C: PoolableConnection> PooledConnection<C> {
    /// Marks this connection as unhealthy and discards it instead of returning it to the pool.
    pub fn discard(mut self) {
        self.entry = None;
    }

    /// Marks the underlying connection dirty so it will be reset or evicted when dropped.
    pub fn mark_dirty(&mut self) {
        self.deref_mut().pool_mark_dirty();
    }
}

impl<C: PoolableConnection> Deref for PooledConnection<C> {
    type Target = C;

    #[expect(
        clippy::expect_used,
        reason = "entry is only taken in Drop or discard(self)"
    )]
    fn deref(&self) -> &Self::Target {
        &self
            .entry
            .as_ref()
            .expect("PooledConnection entry is always present until drop")
            .conn
    }
}

impl<C: PoolableConnection> DerefMut for PooledConnection<C> {
    #[expect(
        clippy::expect_used,
        reason = "entry is only taken in Drop or discard(self)"
    )]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self
            .entry
            .as_mut()
            .expect("PooledConnection entry is always present until drop")
            .conn
    }
}

impl<C: PoolableConnection> Drop for PooledConnection<C> {
    fn drop(&mut self) {
        let active_permit = self.active_permit.take();
        let Some(entry) = self.entry.take() else {
            drop(active_permit);
            return;
        };

        if !entry.conn.pool_is_dirty() || self.pool.is_closed() {
            self.pool.return_entry(entry);
            // Release active_count + semaphore permit after returning the entry so `close()` sees
            // any returned entry before `active_count` drops to 0, and waking `get()` waiters
            // reuse idle connections.
            drop(active_permit);
            return;
        }

        // Dirty connection: never return it directly to `idle`. Attempt async rollback/reset while
        // holding `active_permit` so `max_connections` is respected, `close()` waits for cleanup,
        // and subsequent checkouts observe clean state; evict and close on failure or when outside
        // a Tokio runtime.
        #[cfg(not(target_family = "wasm"))]
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let pool = Arc::clone(&self.pool);
            drop(handle.spawn(async move {
                let mut entry = entry;
                let cleaned = !pool.is_closed()
                    && !entry.is_max_lifetime_expired(&pool.config)
                    && entry.conn.pool_reset().await.is_ok()
                    && !entry.conn.pool_is_dirty();
                if cleaned {
                    pool.return_entry(entry);
                } else {
                    drop(entry.conn.pool_close().await);
                }
                drop(active_permit);
            }));
            return;
        }

        drop(entry);
        drop(active_permit);
    }
}

/// Generic, zero-boxing async connection pool for a concrete [`TypedDriver`].
pub struct Pool<D: TypedDriver> {
    driver: Arc<D>,
    url: Arc<str>,
    inner: Arc<PoolInner<D::Connection>>,
    after_connect: Option<AfterConnect<D::Connection>>,
}

impl<D: TypedDriver> Debug for Pool<D> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pool")
            .field("driver", &self.driver)
            .field("url", &crate::redact_url(&self.url))
            .field("inner", &self.inner)
            .field("after_connect", &self.after_connect)
            .finish()
    }
}

impl<D: TypedDriver> Clone for Pool<D> {
    fn clone(&self) -> Self {
        Self {
            driver: Arc::clone(&self.driver),
            url: Arc::clone(&self.url),
            inner: Arc::clone(&self.inner),
            after_connect: self.after_connect.clone(),
        }
    }
}

impl<D: TypedDriver> Pool<D> {
    /// Creates a new connection pool for `driver` and `url`.
    #[must_use]
    pub fn new(driver: D, url: impl Into<Arc<str>>, config: PoolConfig) -> Self {
        let inner = Arc::new(PoolInner::new(config));
        inner.ensure_reaper_started();
        Self {
            driver: Arc::new(driver),
            url: url.into(),
            inner,
            after_connect: None,
        }
    }

    /// Configures an async hook invoked on every newly established connection before checkout.
    ///
    /// If the hook returns an error, the connection is closed and the error is propagated to the
    /// caller of [`Pool::get`]. The hook runs under the same `acquire_timeout` budget as
    /// establishing the connection.
    #[must_use]
    pub fn with_after_connect<F>(mut self, hook: F) -> Self
    where
        F: for<'a> Fn(&'a mut D::Connection) -> BoxFuture<'a, Result<()>> + Send + Sync + 'static,
    {
        self.after_connect = Some(AfterConnect(Arc::new(hook)));
        self
    }

    /// Acquires a pooled concrete connection, establishing a new one if needed.
    ///
    /// The configured [`PoolConfig::acquire_timeout`] bounds the full acquisition path, including
    /// waiting for a permit, health checking idle connections, establishing a new connection, and
    /// running any `after_connect` hook.
    ///
    /// # Errors
    /// Returns [`ErrorKind::PoolTimeout`](crate::ErrorKind::PoolTimeout) if acquiring a connection
    /// exceeds `acquire_timeout`, [`ErrorKind::Connection`](crate::ErrorKind::Connection) if the
    /// pool has been closed, or a driver/hook error if establishing or initializing a connection
    /// fails.
    pub async fn get(&self) -> Result<PooledConnection<D::Connection>> {
        acquire_connection(
            &self.inner,
            || self.driver.connect(&self.url),
            self.after_connect.as_ref(),
        )
        .await
    }

    /// Returns a snapshot of current pool statistics.
    #[must_use]
    pub fn stats(&self) -> PoolStats {
        self.inner.stats()
    }

    /// Returns `true` if [`Pool::close`] has been called on this pool.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Closes and drops all idle connections that have exceeded `idle_timeout` or `max_lifetime`.
    ///
    /// Returns the number of expired connections reaped.
    pub async fn reap_idle(&self) -> usize {
        self.inner.reap_idle().await
    }

    /// Closes and drops all currently idle connections in the pool.
    pub async fn close_idle(&self) {
        self.inner.close_idle().await;
    }

    /// Gracefully shuts down the pool, preventing new acquisitions, closing all idle connections,
    /// stopping the background reaper, and waiting until all checked-out connections are returned
    /// or discarded and closed.
    pub async fn close(&self) {
        self.inner.close().await;
    }
}

/// Dyn-erased URL-based async connection pool working with any registered [`Driver`].
#[derive(Clone)]
pub struct DynPool {
    driver: Arc<dyn Driver>,
    url: Arc<str>,
    inner: Arc<PoolInner<Box<dyn Connection>>>,
    after_connect: Option<AfterConnect<dyn Connection>>,
}

impl Debug for DynPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DynPool")
            .field("driver", &self.driver)
            .field("url", &crate::redact_url(&self.url))
            .field("inner", &self.inner)
            .field("after_connect", &self.after_connect)
            .finish()
    }
}

impl DynPool {
    /// Creates a new [`DynPool`] by resolving the driver for `url` via [`DriverManager`].
    ///
    /// # Errors
    /// Returns [`ErrorKind::InvalidUrl`](crate::ErrorKind::InvalidUrl) or
    /// [`ErrorKind::DriverNotFound`](crate::ErrorKind::DriverNotFound) if the scheme is unrecognized.
    pub fn from_url(url: impl Into<Arc<str>>, config: PoolConfig) -> Result<Self> {
        let url: Arc<str> = url.into();
        let parsed = url::Url::parse(&url)?;
        let scheme = parsed.scheme();
        let driver = DriverManager::get(scheme)?.ok_or_else(|| Error::driver_not_found(scheme))?;
        Ok(Self::new(driver, url, config))
    }

    /// Creates a new [`DynPool`] directly from an explicit [`Driver`] handle.
    #[must_use]
    pub fn new(driver: Arc<dyn Driver>, url: impl Into<Arc<str>>, config: PoolConfig) -> Self {
        let inner = Arc::new(PoolInner::new(config));
        inner.ensure_reaper_started();
        Self {
            driver,
            url: url.into(),
            inner,
            after_connect: None,
        }
    }

    /// Configures an async hook invoked on every newly established connection before checkout.
    ///
    /// If the hook returns an error, the connection is closed and the error is propagated to the
    /// caller of [`DynPool::get`]. The hook runs under the same `acquire_timeout` budget as
    /// establishing the connection.
    #[must_use]
    pub fn with_after_connect<F>(mut self, hook: F) -> Self
    where
        F: for<'a> Fn(&'a mut (dyn Connection + 'static)) -> BoxFuture<'a, Result<()>>
            + Send
            + Sync
            + 'static,
    {
        self.after_connect = Some(AfterConnect(Arc::new(hook)));
        self
    }

    /// Acquires a pooled `Box<dyn Connection>`.
    ///
    /// The configured [`PoolConfig::acquire_timeout`] bounds the full acquisition path, including
    /// waiting for a permit, health checking idle connections, establishing a new connection, and
    /// running any `after_connect` hook.
    ///
    /// # Errors
    /// Returns [`ErrorKind::PoolTimeout`](crate::ErrorKind::PoolTimeout) if acquiring a connection
    /// exceeds `acquire_timeout`, [`ErrorKind::Connection`](crate::ErrorKind::Connection) if the
    /// pool has been closed, or a driver/hook error if establishing or initializing a connection
    /// fails.
    pub async fn get(&self) -> Result<PooledConnection<Box<dyn Connection>>> {
        acquire_connection(
            &self.inner,
            || self.driver.connect(&self.url),
            self.after_connect.as_ref(),
        )
        .await
    }

    /// Returns a snapshot of current pool statistics.
    #[must_use]
    pub fn stats(&self) -> PoolStats {
        self.inner.stats()
    }

    /// Returns `true` if [`DynPool::close`] has been called on this pool.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.inner.is_closed()
    }

    /// Closes and drops all idle connections that have exceeded `idle_timeout` or `max_lifetime`.
    ///
    /// Returns the number of expired connections reaped.
    pub async fn reap_idle(&self) -> usize {
        self.inner.reap_idle().await
    }

    /// Closes and drops all currently idle connections in the pool.
    pub async fn close_idle(&self) {
        self.inner.close_idle().await;
    }

    /// Gracefully shuts down the pool, preventing new acquisitions, closing all idle connections,
    /// stopping the background reaper, and waiting until all checked-out connections are returned
    /// or discarded and closed.
    pub async fn close(&self) {
        self.inner.close().await;
    }
}

#[cfg(not(target_family = "wasm"))]
type Deadline = Option<tokio::time::Instant>;

#[cfg(target_family = "wasm")]
type Deadline = ();

#[cfg(not(target_family = "wasm"))]
fn compute_deadline(timeout: Duration) -> Deadline {
    tokio::time::Instant::now().checked_add(timeout)
}

#[cfg(target_family = "wasm")]
const fn compute_deadline(_timeout: Duration) -> Deadline {}

async fn run_until_deadline<F, T>(deadline: Deadline, timeout: Duration, future: F) -> Result<T>
where
    F: Future<Output = T>,
{
    #[cfg(not(target_family = "wasm"))]
    {
        match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, future)
                .await
                .map_err(|_elapsed| {
                    Error::pool_timeout(format!(
                        "timed out after {timeout:?} acquiring a connection"
                    ))
                }),
            None => Ok(future.await),
        }
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = (deadline, timeout);
        Ok(future.await)
    }
}

async fn acquire_permit(
    semaphore: &Arc<Semaphore>,
    deadline: Deadline,
    timeout: Duration,
) -> Result<OwnedSemaphorePermit> {
    run_until_deadline(deadline, timeout, Arc::clone(semaphore).acquire_owned())
        .await?
        .map_err(|_closed| Error::connection("connection pool closed"))
}

async fn validate_idle_entry<C: PoolableConnection>(
    inner: &PoolInner<C>,
    entry: &mut IdleEntry<C>,
    deadline: Deadline,
    timeout: Duration,
) -> Result<bool> {
    if entry.is_expired(&inner.config) {
        return Ok(false);
    }
    if entry.conn.pool_is_dirty() {
        let reset_ok = run_until_deadline(deadline, timeout, entry.conn.pool_reset())
            .await?
            .is_ok();
        if !reset_ok || entry.conn.pool_is_dirty() {
            return Ok(false);
        }
    }
    Ok(!inner.config.test_before_acquire
        || run_until_deadline(deadline, timeout, entry.conn.pool_is_healthy()).await?)
}

async fn acquire_connection<C, ConnectFut>(
    inner: &Arc<PoolInner<C>>,
    connect: impl FnOnce() -> ConnectFut,
    after_connect: Option<&AfterConnect<C::HookTarget>>,
) -> Result<PooledConnection<C>>
where
    C: HookTargetConnection,
    ConnectFut: Future<Output = Result<C>>,
{
    if inner.is_closed() {
        return Err(Error::connection("connection pool closed"));
    }
    inner.ensure_reaper_started();

    let timeout = inner.config.acquire_timeout;
    let deadline = compute_deadline(timeout);
    let permit = acquire_permit(&inner.semaphore, deadline, timeout).await?;
    let active_permit = ActivePermit::new(Arc::clone(inner), permit);

    if inner.is_closed() {
        return Err(Error::connection("connection pool closed"));
    }

    while let Some(mut entry) = inner.pop_idle() {
        if !validate_idle_entry(inner, &mut entry, deadline, timeout).await? {
            drop(run_until_deadline(deadline, timeout, entry.conn.pool_close()).await?);
            continue;
        }
        if inner.is_closed() {
            drop(entry.conn.pool_close().await);
            return Err(Error::connection("connection pool closed"));
        }
        return Ok(PooledConnection {
            entry: Some(entry),
            pool: Arc::clone(inner),
            active_permit: Some(active_permit),
        });
    }

    let mut conn = run_until_deadline(deadline, timeout, connect()).await??;
    if inner.is_closed() {
        drop(conn.pool_close().await);
        return Err(Error::connection("connection pool closed"));
    }

    if let Some(hook) = after_connect {
        match run_until_deadline(deadline, timeout, (hook.0)(conn.as_hook_target())).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                drop(conn.pool_close().await);
                return Err(err);
            }
            Err(timeout_err) => {
                return Err(timeout_err);
            }
        }
    }

    if inner.is_closed() {
        drop(conn.pool_close().await);
        return Err(Error::connection("connection pool closed"));
    }

    Ok(PooledConnection {
        entry: Some(IdleEntry::new(conn)),
        pool: Arc::clone(inner),
        active_permit: Some(active_permit),
    })
}

#[cfg(not(target_family = "wasm"))]
async fn wait_for_reap_or_shutdown<C: PoolableConnection>(
    shutdown: &Notify,
    weak: &std::sync::Weak<PoolInner<C>>,
    interval: Duration,
) -> Option<Arc<PoolInner<C>>> {
    let mut shutdown_fut = std::pin::pin!(shutdown.notified());
    let mut sleep_fut = std::pin::pin!(tokio::time::sleep(interval));
    shutdown_fut.as_mut().enable();
    weak.upgrade().filter(|inner| !inner.is_closed())?;
    std::future::poll_fn(|cx| {
        if shutdown_fut.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(None);
        }
        if sleep_fut.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(weak.upgrade().filter(|inner| !inner.is_closed()));
        }
        std::task::Poll::Pending
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MockConnection, MockDriver};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn test_dyn_pool_reuse_and_timeout() -> Result<()> {
        let created = Arc::new(AtomicUsize::new(0));
        let created_clone = Arc::clone(&created);

        let mut driver = MockDriver::new();
        driver.expect_identifier().returning(|| "pool_test");
        driver.expect_connect().returning(move |_| {
            created_clone.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(MockConnection::new()))
        });

        let pool = DynPool::new(
            Arc::new(driver),
            "pool_test://",
            PoolConfig {
                max_connections: 1,
                acquire_timeout: Duration::from_millis(50),
                ..Default::default()
            },
        );

        let conn1 = pool.get().await?;
        assert_eq!(created.load(Ordering::SeqCst), 1);
        assert_eq!(pool.stats().active, 1);

        // Pool exhausted -> should time out cleanly.
        let err = pool.get().await.expect_err("expected pool timeout");
        assert!(matches!(err.kind(), crate::ErrorKind::PoolTimeout(_)));
        assert!(err.is_retryable());

        // Returning conn1 makes it idle and reused without creating a 2nd connection.
        drop(conn1);
        assert_eq!(pool.stats().idle, 1);
        let conn2 = pool.get().await?;
        assert_eq!(created.load(Ordering::SeqCst), 1);
        drop(conn2);
        Ok(())
    }

    #[derive(Debug)]
    struct TestTypedConn {
        id: usize,
        healthy: Arc<AtomicBool>,
        closed: Arc<AtomicUsize>,
        dirty: bool,
        reset_ok: Arc<AtomicBool>,
        resets: Arc<AtomicUsize>,
    }

    impl TypedConnection for TestTypedConn {
        type QueryResult<'c> = crate::result::MemoryQueryResult;

        fn url(&self) -> &'static str {
            "typed_pool://"
        }

        fn execute_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [crate::ValueRef<'p>],
        ) -> impl Future<Output = Result<u64>> + Send
        where
            'c: 'p,
        {
            std::future::ready(Ok(1))
        }

        fn query_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [crate::ValueRef<'p>],
        ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
        where
            'c: 'p,
        {
            std::future::ready(Ok(crate::result::MemoryQueryResult::default()))
        }

        fn is_dirty(&self) -> bool {
            self.dirty
        }

        fn mark_dirty(&mut self) {
            self.dirty = true;
        }

        fn reset(&mut self) -> impl Future<Output = Result<()>> + Send {
            self.resets.fetch_add(1, Ordering::SeqCst);
            std::future::ready(if self.reset_ok.load(Ordering::SeqCst) {
                self.dirty = false;
                Ok(())
            } else {
                Err(Error::connection("reset failed"))
            })
        }

        fn close(&mut self) -> impl Future<Output = Result<()>> + Send {
            self.closed.fetch_add(1, Ordering::SeqCst);
            async { Ok(()) }
        }

        fn is_healthy(&mut self) -> impl Future<Output = bool> + Send {
            let h = self.healthy.load(Ordering::SeqCst);
            async move { h }
        }
    }

    #[derive(Debug)]
    struct TestTypedDriver {
        next_id: Arc<AtomicUsize>,
        healthy: Arc<AtomicBool>,
        closed: Arc<AtomicUsize>,
        reset_ok: Arc<AtomicBool>,
        resets: Arc<AtomicUsize>,
    }

    impl TestTypedDriver {
        fn new(
            next_id: Arc<AtomicUsize>,
            healthy: Arc<AtomicBool>,
            closed: Arc<AtomicUsize>,
        ) -> Self {
            Self {
                next_id,
                healthy,
                closed,
                reset_ok: Arc::new(AtomicBool::new(true)),
                resets: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl TypedDriver for TestTypedDriver {
        type Connection = TestTypedConn;

        fn identifier(&self) -> &'static str {
            "typed_pool"
        }

        fn connect(&self, _url: &str) -> impl Future<Output = Result<Self::Connection>> + Send {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let healthy = Arc::clone(&self.healthy);
            let closed = Arc::clone(&self.closed);
            let reset_ok = Arc::clone(&self.reset_ok);
            let resets = Arc::clone(&self.resets);
            async move {
                Ok(TestTypedConn {
                    id,
                    healthy,
                    closed,
                    dirty: false,
                    reset_ok,
                    resets,
                })
            }
        }
    }

    fn assert_id_and_discard(conn: PooledConnection<TestTypedConn>, expected_id: usize) {
        assert_eq!(conn.id, expected_id);
        conn.discard();
    }

    #[tokio::test]
    async fn test_typed_pool_deref_discard_health_and_close_idle() -> Result<()> {
        let next_id = Arc::new(AtomicUsize::new(1));
        let healthy = Arc::new(AtomicBool::new(true));
        let closed = Arc::new(AtomicUsize::new(0));
        let driver = TestTypedDriver::new(
            Arc::clone(&next_id),
            Arc::clone(&healthy),
            Arc::clone(&closed),
        );
        assert_eq!(driver.identifier(), "typed_pool");
        let pool = Pool::new(
            driver,
            "typed_pool://",
            PoolConfig {
                max_connections: 2,
                test_before_acquire: true,
                ..Default::default()
            },
        );
        let pool_clone = pool.clone();

        // Deref / DerefMut and reuse
        let mut c1 = pool.get().await?;
        assert_eq!(c1.id, 1);
        assert_eq!(c1.url(), "typed_pool://");
        let _ = c1.execute_refs("SELECT 1", &[]).await?;
        let _ = c1.query_refs("SELECT 1", &[]).await?;
        drop(c1);
        assert_eq!(pool.stats().idle, 1);

        assert_id_and_discard(pool_clone.get().await?, 1);
        assert_eq!(pool.stats().idle, 0);

        // Unhealthy connection gets evicted and closed
        let c3 = pool.get().await?;
        assert_eq!(c3.id, 2);
        drop(c3);
        healthy.store(false, Ordering::SeqCst);
        let c4 = pool.get().await?;
        assert_eq!(c4.id, 3);
        assert_eq!(closed.load(Ordering::SeqCst), 1);

        // Return c4 and close_idle
        drop(c4);
        assert_eq!(pool.stats().idle, 1);
        pool.close_idle().await;
        assert_eq!(pool.stats().idle, 0);
        assert_eq!(closed.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn test_pool_expiration() -> Result<()> {
        // Test idle_timeout and max_lifetime expiration
        let next_id = Arc::new(AtomicUsize::new(1));
        let driver = TestTypedDriver::new(
            Arc::clone(&next_id),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        );
        let pool = Pool::new(
            driver,
            "typed_pool://",
            PoolConfig {
                max_connections: 1,
                idle_timeout: Some(Duration::from_millis(5)),
                max_lifetime: Some(Duration::from_millis(5)),
                ..Default::default()
            },
        );
        let c1 = pool.get().await?;
        tokio::time::sleep(Duration::from_millis(10)).await;
        // Expired on return_entry -> dropped instead of pushed to idle
        drop(c1);
        assert_eq!(pool.stats().idle, 0);

        // Also test expiration inside pop_valid_idle
        let driver2 = TestTypedDriver::new(
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        );
        let pool2 = Pool::new(
            driver2,
            "typed_pool://",
            PoolConfig {
                max_connections: 1,
                idle_timeout: None,
                max_lifetime: Some(Duration::from_millis(15)),
                ..Default::default()
            },
        );
        let c = pool2.get().await?;
        drop(c);
        assert_eq!(pool2.stats().idle, 1);
        tokio::time::sleep(Duration::from_millis(25)).await;
        let fresh = pool2.get().await?;
        assert_eq!(fresh.id, 2);
        drop(fresh);
        Ok(())
    }

    #[tokio::test]
    async fn test_dyn_pool_from_url_close_idle_and_eviction() -> Result<()> {
        // DynPool::from_url, close_idle, test_before_acquire eviction
        assert!(DynPool::from_url("not a url", PoolConfig::default()).is_err());
        assert!(matches!(
            DynPool::from_url("nosuchpooldriver://db", PoolConfig::default())
                .map_err(Error::into_kind),
            Err(crate::ErrorKind::DriverNotFound(_))
        ));

        let mut mock = MockDriver::new();
        mock.expect_identifier().returning(|| "dynpoolurl");
        mock.expect_connect()
            .returning(|_| Ok(Box::new(MockConnection::new())));
        DriverManager::add(Arc::new(mock))?;

        let dyn_pool = DynPool::from_url(
            "dynpoolurl://db",
            PoolConfig {
                max_connections: 2,
                test_before_acquire: true,
                ..Default::default()
            },
        )?;
        let c = dyn_pool.get().await?;
        drop(c);
        assert_eq!(dyn_pool.stats().idle, 1);
        let c2 = dyn_pool.get().await?;
        drop(c2);
        dyn_pool.close_idle().await;
        assert_eq!(dyn_pool.stats().idle, 0);

        // DynPool unhealthy connection eviction when test_before_acquire is true
        let unhealthy_flag = Arc::new(AtomicBool::new(true));
        let closed_count = Arc::new(AtomicUsize::new(0));
        let created_count = Arc::new(AtomicUsize::new(0));
        let created_clone = Arc::clone(&created_count);
        let healthy_clone = Arc::clone(&unhealthy_flag);
        let closed_clone = Arc::clone(&closed_count);

        let mut health_driver = MockDriver::new();
        health_driver.expect_identifier().returning(|| "dynhealth");
        health_driver.expect_connect().returning(move |_| {
            let id = created_clone.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(crate::DynConnection::new(TestTypedConn {
                id,
                healthy: Arc::clone(&healthy_clone),
                closed: Arc::clone(&closed_clone),
                dirty: false,
                reset_ok: Arc::new(AtomicBool::new(true)),
                resets: Arc::new(AtomicUsize::new(0)),
            })))
        });

        let health_pool = DynPool::new(
            Arc::new(health_driver),
            "dynhealth://",
            PoolConfig {
                max_connections: 1,
                test_before_acquire: true,
                ..Default::default()
            },
        );
        let conn = health_pool.get().await?;
        drop(conn);
        unhealthy_flag.store(false, Ordering::SeqCst);
        let fresh_dyn = health_pool.get().await?;
        drop(fresh_dyn);
        assert_eq!(created_count.load(Ordering::SeqCst), 2);
        assert_eq!(closed_count.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn test_pool_long_active_checkout_not_idle_expired_and_zero_max_clamped() -> Result<()> {
        let next_id = Arc::new(AtomicUsize::new(1));
        let driver = TestTypedDriver::new(
            Arc::clone(&next_id),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        );
        let pool = Pool::new(
            driver,
            "typed_pool://",
            PoolConfig {
                max_connections: 0, // clamped to 1
                idle_timeout: Some(Duration::from_millis(15)),
                max_lifetime: None,
                ..Default::default()
            },
        );
        assert_eq!(pool.stats().max_connections, 1);

        let conn = pool.get().await?;
        assert_eq!(conn.id, 1);
        // Hold active longer than idle_timeout, then return -> should stay in idle pool!
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(conn);
        assert_eq!(pool.stats().idle, 1);

        let reused = pool.get().await?;
        assert_eq!(reused.id, 1);
        drop(reused);
        Ok(())
    }

    #[derive(Debug)]
    struct SlowTypedConn {
        id: usize,
        health_delay: Duration,
        closed: Arc<AtomicUsize>,
    }

    impl TypedConnection for SlowTypedConn {
        type QueryResult<'c> = crate::result::MemoryQueryResult;

        fn url(&self) -> &'static str {
            "slow_pool://"
        }

        fn execute_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [crate::ValueRef<'p>],
        ) -> impl Future<Output = Result<u64>> + Send
        where
            'c: 'p,
        {
            std::future::ready(Ok(0))
        }

        fn query_refs<'c, 'p>(
            &'c mut self,
            _sql: &'p str,
            _params: &'p [crate::ValueRef<'p>],
        ) -> impl Future<Output = Result<Self::QueryResult<'c>>> + Send
        where
            'c: 'p,
        {
            std::future::ready(Ok(crate::result::MemoryQueryResult::default()))
        }

        async fn is_healthy(&mut self) -> bool {
            if !self.health_delay.is_zero() {
                tokio::time::sleep(self.health_delay).await;
            }
            true
        }

        fn close(&mut self) -> impl Future<Output = Result<()>> + Send {
            self.closed.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(()))
        }
    }

    #[derive(Debug)]
    struct SlowTypedDriver {
        next_id: Arc<AtomicUsize>,
        connect_delay: Arc<Mutex<Duration>>,
        health_delay: Arc<Mutex<Duration>>,
        connect_started: Option<Arc<Notify>>,
        closed: Arc<AtomicUsize>,
    }

    impl TypedDriver for SlowTypedDriver {
        type Connection = SlowTypedConn;

        fn identifier(&self) -> &'static str {
            "slow_pool"
        }

        async fn connect(&self, _url: &str) -> Result<Self::Connection> {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            if let Some(notify) = &self.connect_started {
                notify.notify_waiters();
            }
            let delay = *self
                .connect_delay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let health_delay = *self
                .health_delay
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(SlowTypedConn {
                id,
                health_delay,
                closed: Arc::clone(&self.closed),
            })
        }
    }

    #[tokio::test]
    async fn test_pool_after_connect_success_reuse_and_failure() -> Result<()> {
        let closed = Arc::new(AtomicUsize::new(0));
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let fail_first = Arc::new(AtomicBool::new(true));

        let driver = TestTypedDriver::new(
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicBool::new(true)),
            Arc::clone(&closed),
        );
        let hook_calls_clone = Arc::clone(&hook_calls);
        let fail_first_clone = Arc::clone(&fail_first);
        let pool = Pool::new(
            driver,
            "typed_pool://",
            PoolConfig {
                max_connections: 1,
                reap_interval: None,
                ..Default::default()
            },
        )
        .with_after_connect(move |conn| {
            let calls = Arc::clone(&hook_calls_clone);
            let fail = Arc::clone(&fail_first_clone);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if fail.swap(false, Ordering::SeqCst) {
                    return Err(Error::connection("init failed"));
                }
                assert_eq!(conn.url(), "typed_pool://");
                Ok(())
            })
        });

        assert!(format!("{pool:?}").contains("AfterConnect(..)"));
        let pool_clone = pool.clone();

        // First attempt fails in after_connect -> closes connection and releases permit.
        let err = pool.get().await.expect_err("expected after_connect error");
        assert!(matches!(err.kind(), crate::ErrorKind::Connection(_)));
        assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert_eq!(pool.stats().active, 0);

        // Second attempt succeeds and runs after_connect once.
        let conn1 = pool_clone.get().await?;
        assert_eq!(conn1.id, 2);
        assert_eq!(hook_calls.load(Ordering::SeqCst), 2);
        drop(conn1);

        // Reusing idle connection does NOT re-run after_connect.
        let conn2 = pool.get().await?;
        assert_eq!(conn2.id, 2);
        assert_eq!(hook_calls.load(Ordering::SeqCst), 2);
        drop(conn2);
        Ok(())
    }

    #[tokio::test]
    async fn test_dyn_pool_after_connect_and_close() -> Result<()> {
        let closed = Arc::new(AtomicUsize::new(0));
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let fail_first = Arc::new(AtomicBool::new(true));

        let closed_for_driver = Arc::clone(&closed);
        let next_id = Arc::new(AtomicUsize::new(1));
        let mut driver = MockDriver::new();
        driver.expect_identifier().returning(|| "dyn_hook");
        driver.expect_connect().returning(move |_| {
            let id = next_id.fetch_add(1, Ordering::SeqCst);
            Ok(Box::new(crate::DynConnection::new(TestTypedConn {
                id,
                healthy: Arc::new(AtomicBool::new(true)),
                closed: Arc::clone(&closed_for_driver),
                dirty: false,
                reset_ok: Arc::new(AtomicBool::new(true)),
                resets: Arc::new(AtomicUsize::new(0)),
            })))
        });

        let hook_calls_clone = Arc::clone(&hook_calls);
        let fail_first_clone = Arc::clone(&fail_first);
        let pool = DynPool::new(
            Arc::new(driver),
            "dyn_hook://",
            PoolConfig {
                max_connections: 2,
                idle_timeout: Some(Duration::from_millis(15)),
                max_lifetime: None,
                reap_interval: None,
                ..Default::default()
            },
        )
        .with_after_connect(move |conn| {
            let calls = Arc::clone(&hook_calls_clone);
            let fail = Arc::clone(&fail_first_clone);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if fail.swap(false, Ordering::SeqCst) {
                    return Err(Error::connection("dyn init failed"));
                }
                assert_eq!(conn.url(), "typed_pool://");
                Ok(())
            })
        });

        assert!(pool.get().await.is_err());
        assert_eq!(closed.load(Ordering::SeqCst), 1);

        let conn = pool.get().await?;
        assert_eq!(hook_calls.load(Ordering::SeqCst), 2);
        drop(conn);
        assert_eq!(pool.reap_idle().await, 0);
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(pool.reap_idle().await, 1);
        assert_eq!(closed.load(Ordering::SeqCst), 2);

        let active = pool.get().await?;
        let pool_for_close = pool.clone();
        let close_task = tokio::spawn(async move {
            pool_for_close.close().await;
        });
        tokio::task::yield_now().await;
        assert!(pool.is_closed());
        assert!(matches!(
            pool.get().await.map_err(Error::into_kind),
            Err(crate::ErrorKind::Connection(_))
        ));
        drop(active);
        close_task.await.expect("close task panicked");
        assert_eq!(closed.load(Ordering::SeqCst), 3);
        Ok(())
    }

    #[tokio::test]
    async fn test_full_acquire_timeout_bounds_connect_health_and_after_connect() -> Result<()> {
        let connect_delay = Arc::new(Mutex::new(Duration::from_millis(120)));
        let health_delay = Arc::new(Mutex::new(Duration::ZERO));
        let closed = Arc::new(AtomicUsize::new(0));
        let driver = SlowTypedDriver {
            next_id: Arc::new(AtomicUsize::new(1)),
            connect_delay: Arc::clone(&connect_delay),
            health_delay: Arc::clone(&health_delay),
            connect_started: None,
            closed: Arc::clone(&closed),
        };
        let pool = Pool::new(
            driver,
            "slow_pool://",
            PoolConfig {
                max_connections: 1,
                acquire_timeout: Duration::from_millis(30),
                test_before_acquire: true,
                reap_interval: None,
                ..Default::default()
            },
        );

        // 1. Slow connect() hits acquire_timeout and releases the permit.
        let err = pool.get().await.expect_err("expected connect timeout");
        assert!(matches!(err.kind(), crate::ErrorKind::PoolTimeout(_)));
        assert_eq!(pool.stats().active, 0);

        // 2. Make connect fast and health check slow -> hits acquire_timeout during health probe.
        *connect_delay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Duration::ZERO;
        *health_delay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Duration::from_millis(120);
        let conn = pool.get().await?;
        drop(conn);
        assert_eq!(pool.stats().idle, 1);

        let err = pool.get().await.expect_err("expected health timeout");
        assert!(matches!(err.kind(), crate::ErrorKind::PoolTimeout(_)));
        assert_eq!(pool.stats().idle, 0);
        assert_eq!(pool.stats().active, 0);

        // 3. Slow after_connect hook hits acquire_timeout.
        *health_delay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Duration::ZERO;
        let hook_pool = pool.with_after_connect(|_conn| Box::pin(std::future::pending()));
        let err = hook_pool
            .get()
            .await
            .expect_err("expected after_connect timeout");
        assert!(matches!(err.kind(), crate::ErrorKind::PoolTimeout(_)));
        assert_eq!(hook_pool.stats().active, 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_background_idle_reaper_and_lazy_start() -> Result<()> {
        let closed = Arc::new(AtomicUsize::new(0));
        let driver = TestTypedDriver::new(
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicBool::new(true)),
            Arc::clone(&closed),
        );
        // Construct pool outside a Tokio runtime to verify lazy reaper startup on first get().
        let pool = std::thread::spawn(move || {
            Pool::new(
                driver,
                "typed_pool://",
                PoolConfig {
                    max_connections: 2,
                    acquire_timeout: Duration::MAX,
                    idle_timeout: Some(Duration::from_millis(20)),
                    max_lifetime: None,
                    reap_interval: Some(Duration::from_millis(10)),
                    ..Default::default()
                },
            )
        })
        .join()
        .expect("pool construction thread panicked");

        let conn = pool.get().await?;
        drop(conn);
        assert_eq!(pool.stats().idle, 1);

        // Background reaper should close the idle connection without any further get() call.
        for _ in 0..30 {
            if pool.stats().idle == 0 && closed.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(pool.stats().idle, 0);
        assert_eq!(closed.load(Ordering::SeqCst), 1);

        // Dropping the pool signals reaper shutdown cleanly.
        drop(pool);
        tokio::task::yield_now().await;
        Ok(())
    }

    #[tokio::test]
    async fn test_pool_close_drains_idle_waits_for_active_and_cancels_waiters() -> Result<()> {
        let closed = Arc::new(AtomicUsize::new(0));
        let driver = TestTypedDriver::new(
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicBool::new(true)),
            Arc::clone(&closed),
        );
        let pool = Pool::new(
            driver,
            "typed_pool://",
            PoolConfig {
                max_connections: 2,
                acquire_timeout: Duration::from_secs(5),
                reap_interval: Some(Duration::ZERO),
                ..Default::default()
            },
        );

        let c1 = pool.get().await?;
        let c2 = pool.get().await?;
        assert_eq!(pool.stats().active, 2);

        // Return c1 so 1 connection is idle and 1 is active, then initiate close().
        drop(c1);
        assert_eq!(pool.stats().idle, 1);
        assert_eq!(pool.stats().active, 1);

        let close_pool = pool.clone();
        let close_task = tokio::spawn(async move {
            close_pool.close().await;
        });
        tokio::time::sleep(Duration::from_millis(15)).await;
        assert!(pool.is_closed());
        assert!(!close_task.is_finished());
        // Idle c1 was already drained and closed while c2 is still active.
        assert_eq!(pool.stats().idle, 0);
        assert_eq!(closed.load(Ordering::SeqCst), 1);

        // Dropping c2 returns it to closing queue -> close() closes c2 and exits.
        drop(c2);
        tokio::time::timeout(Duration::from_millis(200), close_task)
            .await
            .expect("close should finish after active connection drops")
            .expect("close panicked");
        assert_eq!(closed.load(Ordering::SeqCst), 2);
        assert_eq!(pool.stats().idle, 0);
        assert_eq!(pool.stats().active, 0);

        // Calling close() again is idempotent.
        pool.close().await;
        assert!(matches!(
            pool.get().await.map_err(Error::into_kind),
            Err(crate::ErrorKind::Connection(_))
        ));

        // Verify a waiter blocked on an exhausted pool wakes immediately when close() runs.
        let closed2 = Arc::new(AtomicUsize::new(0));
        let driver2 = TestTypedDriver::new(
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicBool::new(true)),
            Arc::clone(&closed2),
        );
        let pool2 = Pool::new(
            driver2,
            "typed_pool://",
            PoolConfig {
                max_connections: 1,
                acquire_timeout: Duration::from_secs(5),
                reap_interval: None,
                ..Default::default()
            },
        );
        let held = pool2.get().await?;
        let waiter_pool = pool2.clone();
        let waiter = tokio::spawn(async move { waiter_pool.get().await });
        tokio::time::sleep(Duration::from_millis(15)).await;

        let close_pool2 = pool2.clone();
        let close_task2 = tokio::spawn(async move {
            close_pool2.close().await;
        });
        let waiter_res = tokio::time::timeout(Duration::from_millis(200), waiter)
            .await
            .expect("waiter should wake immediately on close")
            .expect("waiter panicked");
        assert!(matches!(
            waiter_res.map_err(Error::into_kind),
            Err(crate::ErrorKind::Connection(_))
        ));
        drop(held);
        tokio::time::timeout(Duration::from_millis(200), close_task2)
            .await
            .expect("close2 should finish after held drops")
            .expect("close2 panicked");
        assert_eq!(closed2.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    #[expect(
        clippy::significant_drop_tightening,
        reason = "conn is intentionally held while close() starts and then consumed by discard"
    )]
    async fn test_pool_close_with_discard() -> Result<()> {
        let closed = Arc::new(AtomicUsize::new(0));
        let driver = TestTypedDriver::new(
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicBool::new(true)),
            Arc::clone(&closed),
        );
        let pool = Pool::new(
            driver,
            "typed_pool://",
            PoolConfig {
                max_connections: 1,
                idle_timeout: None,
                max_lifetime: None,
                ..Default::default()
            },
        );
        let conn = pool.get().await?;
        let close_pool = pool.clone();
        let close_task = tokio::spawn(async move {
            close_pool.close().await;
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_id_and_discard(conn, 1);
        tokio::time::timeout(Duration::from_millis(200), close_task)
            .await
            .expect("close should finish after discard")
            .expect("close panicked");
        Ok(())
    }

    #[tokio::test]
    async fn test_pool_close_with_inflight_connect() -> Result<()> {
        // close() called while connect() is in-flight closes the new connection cleanly.
        let connect_started = Arc::new(Notify::new());
        let slow_closed = Arc::new(AtomicUsize::new(0));
        let slow_driver = SlowTypedDriver {
            next_id: Arc::new(AtomicUsize::new(1)),
            connect_delay: Arc::new(Mutex::new(Duration::from_millis(50))),
            health_delay: Arc::new(Mutex::new(Duration::ZERO)),
            connect_started: Some(Arc::clone(&connect_started)),
            closed: Arc::clone(&slow_closed),
        };
        let slow_pool = Pool::new(
            slow_driver,
            "slow_pool://",
            PoolConfig {
                max_connections: 1,
                reap_interval: None,
                ..Default::default()
            },
        );

        let notified = connect_started.notified();
        let get_pool = slow_pool.clone();
        let get_task = tokio::spawn(async move { get_pool.get().await });
        notified.await;

        slow_pool.close().await;
        let get_res = get_task.await.expect("get task panicked");
        assert!(matches!(
            get_res.map_err(Error::into_kind),
            Err(crate::ErrorKind::Connection(_))
        ));
        assert_eq!(slow_closed.load(Ordering::SeqCst), 1);
        assert_eq!(slow_pool.stats().active, 0);
        Ok(())
    }

    #[tokio::test]
    async fn test_pool_reap_idle_and_close_during_after_connect() -> Result<()> {
        let slow_closed = Arc::new(AtomicUsize::new(0));
        let slow_driver = SlowTypedDriver {
            next_id: Arc::new(AtomicUsize::new(1)),
            connect_delay: Arc::new(Mutex::new(Duration::ZERO)),
            health_delay: Arc::new(Mutex::new(Duration::ZERO)),
            connect_started: None,
            closed: Arc::clone(&slow_closed),
        };
        assert_eq!(slow_driver.identifier(), "slow_pool");

        let pool = Pool::new(
            slow_driver,
            "slow_pool://",
            PoolConfig {
                max_connections: 2,
                idle_timeout: Some(Duration::from_millis(10)),
                test_before_acquire: true,
                reap_interval: None,
                ..Default::default()
            },
        );
        let mut conn = pool.get().await?;
        assert_eq!(conn.url(), "slow_pool://");
        assert_eq!(conn.execute_refs("SELECT 1", &[]).await?, 0);
        let qr = conn.query_refs("SELECT 1", &[]).await?;
        assert!(crate::QueryResult::schema(&qr).is_empty());
        drop(qr);
        drop(conn);

        // Reuse healthy idle connection, then expire and reap_idle()
        let reused = pool.get().await?;
        drop(reused);
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert_eq!(pool.reap_idle().await, 1);

        // Close pool while after_connect hook is in progress
        let hook_started = Arc::new(Notify::new());
        let hook_release = Arc::new(Notify::new());
        let hs = Arc::clone(&hook_started);
        let hr = Arc::clone(&hook_release);
        let hook_pool = pool.with_after_connect(move |_c| {
            let hs = Arc::clone(&hs);
            let hr = Arc::clone(&hr);
            Box::pin(async move {
                hs.notify_waiters();
                hr.notified().await;
                Ok(())
            })
        });
        let notified = hook_started.notified();
        let gp = hook_pool.clone();
        let get_task = tokio::spawn(async move { gp.get().await });
        notified.await;

        let cp = hook_pool.clone();
        let close_task = tokio::spawn(async move { cp.close().await });
        tokio::time::sleep(Duration::from_millis(10)).await;
        hook_release.notify_waiters();

        let res = get_task.await.expect("get task panicked");
        assert!(matches!(
            res.map_err(Error::into_kind),
            Err(crate::ErrorKind::Connection(_))
        ));
        close_task.await.expect("close task panicked");
        Ok(())
    }

    #[tokio::test]
    async fn test_pool_dirty_connection_cleanup_and_eviction() -> Result<()> {
        let next_id = Arc::new(AtomicUsize::new(1));
        let healthy = Arc::new(AtomicBool::new(true));
        let closed = Arc::new(AtomicUsize::new(0));
        let reset_ok = Arc::new(AtomicBool::new(true));
        let resets = Arc::new(AtomicUsize::new(0));
        let driver = TestTypedDriver {
            next_id: Arc::clone(&next_id),
            healthy: Arc::clone(&healthy),
            closed: Arc::clone(&closed),
            reset_ok: Arc::clone(&reset_ok),
            resets: Arc::clone(&resets),
        };
        let pool = Pool::new(
            driver,
            "typed_pool://",
            PoolConfig {
                max_connections: 1,
                reap_interval: None,
                ..Default::default()
            },
        );

        // Dropping an uncommitted transaction marks the connection dirty.
        // PooledConnection::drop spawns async reset and returns the clean connection to idle.
        let mut conn = pool.get().await?;
        assert_eq!(conn.id, 1);
        let tx = conn.begin().await?;
        drop(tx);
        drop(conn);
        let mut conn2 = pool.get().await?;
        assert_eq!(conn2.id, 1);
        assert!(!conn2.is_dirty());
        assert_eq!(resets.load(Ordering::SeqCst), 1);

        // When reset fails, the dirty connection must be closed and evicted (never reused).
        reset_ok.store(false, Ordering::SeqCst);
        PooledConnection::mark_dirty(&mut conn2);
        drop(conn2);

        let mut conn3 = pool.get().await?;
        assert_eq!(conn3.id, 2);
        assert_eq!(resets.load(Ordering::SeqCst), 2);
        assert_eq!(closed.load(Ordering::SeqCst), 1);

        // Dropping a dirty connection while close() is waiting closes it cleanly via close().
        PooledConnection::mark_dirty(&mut conn3);
        let close_pool = pool.clone();
        let close_task = tokio::spawn(async move {
            close_pool.close().await;
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(conn3);
        close_task.await.expect("close task panicked");
        assert_eq!(closed.load(Ordering::SeqCst), 2);

        // DynPool dirty connection reset and eviction path
        let dyn_resets = Arc::new(AtomicUsize::new(0));
        let dyn_resets_clone = Arc::clone(&dyn_resets);
        let dyn_fail_reset = Arc::new(AtomicBool::new(false));
        let dyn_fail_clone = Arc::clone(&dyn_fail_reset);
        let dyn_created = Arc::new(AtomicUsize::new(0));
        let dyn_created_clone = Arc::clone(&dyn_created);

        let mut mock_driver = MockDriver::new();
        mock_driver.expect_identifier().returning(|| "dirty_dyn");
        mock_driver.expect_connect().returning(move |_| {
            dyn_created_clone.fetch_add(1, Ordering::SeqCst);
            let resets_ref = Arc::clone(&dyn_resets_clone);
            let fail_ref = Arc::clone(&dyn_fail_clone);
            let mut conn = MockConnection::new();
            conn.expect_execute().returning(|_, _| Ok(0));
            conn.expect_reset().returning(move || {
                resets_ref.fetch_add(1, Ordering::SeqCst);
                if fail_ref.load(Ordering::SeqCst) {
                    Err(Error::connection("unrecoverable"))
                } else {
                    Ok(())
                }
            });
            Ok(Box::new(conn))
        });

        let dyn_pool = DynPool::new(
            Arc::new(mock_driver),
            "dirty_dyn://",
            PoolConfig {
                max_connections: 1,
                reap_interval: None,
                ..Default::default()
            },
        );
        let mut c = dyn_pool.get().await?;
        let tx = c.begin().await?;
        drop(tx);
        drop(c);
        let mut c2 = dyn_pool.get().await?;
        assert_eq!(dyn_created.load(Ordering::SeqCst), 1);
        assert_eq!(dyn_resets.load(Ordering::SeqCst), 1);
        assert!(!c2.is_dirty());

        dyn_fail_reset.store(true, Ordering::SeqCst);
        PooledConnection::mark_dirty(&mut c2);
        drop(c2);

        let c3 = dyn_pool.get().await?;
        assert_eq!(dyn_created.load(Ordering::SeqCst), 2);
        assert_eq!(dyn_resets.load(Ordering::SeqCst), 2);
        drop(c3);
        Ok(())
    }

    #[tokio::test]
    async fn test_pool_dirty_idle_evicted_on_checkout() -> Result<()> {
        let next_id = Arc::new(AtomicUsize::new(1));
        let healthy = Arc::new(AtomicBool::new(true));
        let closed = Arc::new(AtomicUsize::new(0));
        let reset_ok = Arc::new(AtomicBool::new(false));
        let resets = Arc::new(AtomicUsize::new(0));
        let driver = TestTypedDriver {
            next_id: Arc::clone(&next_id),
            healthy: Arc::clone(&healthy),
            closed: Arc::clone(&closed),
            reset_ok: Arc::clone(&reset_ok),
            resets: Arc::clone(&resets),
        };
        let pool = Pool::new(
            driver,
            "typed_pool://",
            PoolConfig {
                max_connections: 1,
                reap_interval: None,
                ..Default::default()
            },
        );
        let dirty_conn = TestTypedConn {
            id: 99,
            healthy: Arc::clone(&healthy),
            closed: Arc::clone(&closed),
            dirty: true,
            reset_ok: Arc::clone(&reset_ok),
            resets: Arc::clone(&resets),
        };
        pool.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .idle
            .push_front(IdleEntry::new(dirty_conn));
        let mut fresh = pool.get().await?;
        assert_eq!(fresh.id, 1);
        assert!(PoolableConnection::pool_is_healthy(&mut *fresh).await);
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        drop(fresh);

        reset_ok.store(true, Ordering::SeqCst);
        let mut idle = pool.inner.pop_idle().unwrap();
        idle.conn.dirty = true;
        pool.inner.return_entry(idle);
        let recovered = pool.get().await?;
        assert_eq!(recovered.id, 1);
        assert!(!recovered.dirty);
        assert_eq!(resets.load(Ordering::SeqCst), 2);
        drop(recovered);

        let mut mock_driver = MockDriver::new();
        mock_driver.expect_identifier().returning(|| "dirty_idle");
        mock_driver
            .expect_connect()
            .returning(|_| Ok(Box::new(MockConnection::new())));
        let dyn_pool = DynPool::new(
            Arc::new(mock_driver),
            "dirty_idle://",
            PoolConfig {
                max_connections: 1,
                reap_interval: None,
                ..Default::default()
            },
        );
        let mut dirty_dyn = MockConnection::new();
        dirty_dyn.mark_dirty();
        dirty_dyn
            .expect_reset()
            .returning(|| Err(Error::connection("bad")));
        dyn_pool
            .inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .idle
            .push_front(IdleEntry::new(Box::new(dirty_dyn)));
        let mut fresh_dyn = dyn_pool.get().await?;
        assert!(!fresh_dyn.is_dirty());
        assert!(PoolableConnection::pool_is_healthy(&mut *fresh_dyn).await);
        drop(fresh_dyn);
        Ok(())
    }

    #[test]
    fn test_pool_dirty_connection_evicted_without_runtime() -> Result<()> {
        let rt = tokio::runtime::Runtime::new().map_err(|e| Error::io(e.to_string()))?;
        let next_id = Arc::new(AtomicUsize::new(1));
        let driver = TestTypedDriver::new(
            Arc::clone(&next_id),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        );
        let pool = Pool::new(
            driver,
            "typed_pool://",
            PoolConfig {
                max_connections: 1,
                reap_interval: None,
                ..Default::default()
            },
        );
        let mut conn = rt.block_on(pool.get())?;
        conn.mark_dirty();
        // Drop outside Tokio runtime context -> evicted immediately, not returned to idle.
        drop(conn);
        assert_eq!(pool.stats().idle, 0);
        let fresh = rt.block_on(pool.get())?;
        assert_eq!(fresh.id, 2);
        drop(fresh);
        Ok(())
    }

    #[tokio::test]
    async fn closing_pool_during_idle_validation_rejects_checkout() -> Result<()> {
        let closed = Arc::new(AtomicUsize::new(0));
        let driver = SlowTypedDriver {
            next_id: Arc::new(AtomicUsize::new(1)),
            connect_delay: Arc::default(),
            health_delay: Arc::new(Mutex::new(Duration::from_millis(10))),
            connect_started: None,
            closed: Arc::clone(&closed),
        };
        let pool = Pool::new(
            driver,
            "slow_pool://",
            PoolConfig {
                test_before_acquire: true,
                reap_interval: None,
                ..Default::default()
            },
        );
        drop(pool.get().await?);
        let mut checkout = std::pin::pin!(pool.get());
        // Poll through the permit acquisition until the health check suspends.
        assert!(
            checkout
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        assert_eq!(pool.stats().idle, 0);
        let ((), result) = tokio::join!(biased; pool.close(), checkout);
        assert!(matches!(
            result.map_err(Error::into_kind),
            Err(crate::ErrorKind::Connection(_))
        ));
        assert_eq!(closed.load(Ordering::SeqCst), 1);
        assert_eq!(pool.stats().active, 0);
        Ok(())
    }

    #[tokio::test]
    async fn closing_pool_before_permit_wakeup_rejects_checkout() -> Result<()> {
        let driver = TestTypedDriver::new(
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicBool::new(true)),
            Arc::default(),
        );
        let pool = Pool::new(
            driver,
            "typed_pool://",
            PoolConfig {
                max_connections: 1,
                reap_interval: None,
                ..Default::default()
            },
        );
        let held = pool.get().await?;
        let mut checkout = std::pin::pin!(pool.get());
        assert!(
            checkout
                .as_mut()
                .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                .is_pending()
        );
        // The semaphore assigned the permit but the waiting task has yet to resume.
        drop(held);
        pool.inner.closed.store(true, Ordering::Release);
        assert!(matches!(
            checkout.await.map_err(Error::into_kind),
            Err(crate::ErrorKind::Connection(_))
        ));
        pool.close().await;
        assert_eq!(pool.stats().active, 0);
        Ok(())
    }

    #[test]
    fn return_entry_never_exceeds_idle_capacity() {
        let inner = PoolInner::new(PoolConfig {
            max_connections: 1,
            ..Default::default()
        });
        inner.return_entry(IdleEntry::new(1));
        inner.return_entry(IdleEntry::new(2));
        assert_eq!(inner.pop_idle().unwrap().conn, 1);
        assert!(inner.pop_idle().is_none());
    }

    #[test]
    fn test_pool_and_dyn_pool_debug_redacts_credentials() {
        let driver = TestTypedDriver::new(
            Arc::new(AtomicUsize::new(1)),
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicUsize::new(0)),
        );
        let secret_url =
            "postgresql://alice:SuperSecretPw@db.example.com:5432/app?access_token=TokSecret123";
        let pool = Pool::new(
            driver,
            secret_url,
            PoolConfig {
                reap_interval: None,
                ..Default::default()
            },
        );
        let pool_dbg = format!("{pool:?}");
        assert!(pool_dbg.contains("Pool"));
        assert!(!pool_dbg.contains("SuperSecretPw"));
        assert!(!pool_dbg.contains("TokSecret123"));
        assert!(pool_dbg.contains("alice:***@db.example.com:5432/app?access_token=***"));

        let mut mock_driver = MockDriver::new();
        mock_driver.expect_identifier().returning(|| "mock");
        let dyn_pool = DynPool::new(
            Arc::new(mock_driver),
            "jdbc:h2:mem:test;USER=sa;PASSWORD=JdbcSecretPw",
            PoolConfig {
                reap_interval: None,
                ..Default::default()
            },
        );
        let dyn_dbg = format!("{dyn_pool:?}");
        assert!(dyn_dbg.contains("DynPool"));
        assert!(!dyn_dbg.contains("JdbcSecretPw"));
        assert!(dyn_dbg.contains("PASSWORD=***"));
    }
}
