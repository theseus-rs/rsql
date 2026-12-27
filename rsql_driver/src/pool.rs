use crate::connection::{Connection, TypedConnection};
use crate::driver::{Driver, TypedDriver};
use crate::driver_manager::DriverManager;
use crate::error::{Error, Result};
use std::collections::VecDeque;
use std::fmt::Debug;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[cfg(not(target_family = "wasm"))]
use std::time::Instant;

/// Configuration for [`Pool`] and [`DynPool`].
#[derive(Clone, Debug)]
pub struct PoolConfig {
    /// Maximum number of concurrent physical connections managed by the pool.
    pub max_connections: usize,
    /// Maximum duration to wait for an available connection before returning
    /// [`ErrorKind::PoolTimeout`](crate::ErrorKind::PoolTimeout).
    pub acquire_timeout: Duration,
    /// Optional idle duration after which an unused connection is recycled.
    pub idle_timeout: Option<Duration>,
    /// Optional maximum lifetime of a physical connection.
    pub max_lifetime: Option<Duration>,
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
struct PoolInner<C> {
    config: PoolConfig,
    semaphore: Arc<Semaphore>,
    idle: Mutex<VecDeque<IdleEntry<C>>>,
}

impl<C> PoolInner<C> {
    fn new(config: PoolConfig) -> Self {
        let permits = config.max_connections.max(1);
        Self {
            config,
            semaphore: Arc::new(Semaphore::new(permits)),
            idle: Mutex::new(VecDeque::with_capacity(permits)),
        }
    }

    fn pop_valid_idle(&self) -> Option<IdleEntry<C>> {
        let mut queue = self
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while let Some(entry) = queue.pop_front() {
            if !entry.is_expired(&self.config) {
                return Some(entry);
            }
        }
        None
    }

    fn return_entry(&self, mut entry: IdleEntry<C>) {
        // Only check max_lifetime on return; the connection was actively used, not idle.
        if entry.is_max_lifetime_expired(&self.config) {
            return;
        }
        entry.touch();
        let max_connections = self.config.max_connections.max(1);
        let mut queue = self
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if queue.len() < max_connections {
            queue.push_back(entry);
        }
    }

    fn stats(&self) -> PoolStats {
        let max_connections = self.config.max_connections.max(1);
        let available = self.semaphore.available_permits();
        let active = max_connections.saturating_sub(available);
        let idle = self
            .idle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len();
        PoolStats {
            max_connections,
            idle,
            active,
        }
    }
}

/// Checked-out connection guard returned by [`Pool::get`] or [`DynPool::get`].
///
/// Automatically returns the connection to the pool on [`Drop`] unless [`Self::discard`] is
/// called. Preserves each connection's prepared statement cache across checkouts.
#[derive(Debug)]
pub struct PooledConnection<C> {
    entry: Option<IdleEntry<C>>,
    pool: Arc<PoolInner<C>>,
    _permit: OwnedSemaphorePermit,
}

impl<C> PooledConnection<C> {
    /// Marks this connection as unhealthy and discards it instead of returning it to the pool.
    pub fn discard(mut self) {
        self.entry = None;
    }
}

impl<C> Deref for PooledConnection<C> {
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

impl<C> DerefMut for PooledConnection<C> {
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

impl<C> Drop for PooledConnection<C> {
    fn drop(&mut self) {
        if let Some(entry) = self.entry.take() {
            self.pool.return_entry(entry);
        }
    }
}

/// Generic, zero-boxing async connection pool for a concrete [`TypedDriver`].
#[derive(Debug)]
pub struct Pool<D: TypedDriver> {
    driver: Arc<D>,
    url: Arc<str>,
    inner: Arc<PoolInner<D::Connection>>,
}

impl<D: TypedDriver> Clone for Pool<D> {
    fn clone(&self) -> Self {
        Self {
            driver: Arc::clone(&self.driver),
            url: Arc::clone(&self.url),
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<D: TypedDriver> Pool<D> {
    /// Creates a new connection pool for `driver` and `url`.
    #[must_use]
    pub fn new(driver: D, url: impl Into<Arc<str>>, config: PoolConfig) -> Self {
        Self {
            driver: Arc::new(driver),
            url: url.into(),
            inner: Arc::new(PoolInner::new(config)),
        }
    }

    /// Acquires a pooled concrete connection, establishing a new one if needed.
    ///
    /// # Errors
    /// Returns [`ErrorKind::PoolTimeout`](crate::ErrorKind::PoolTimeout) if acquiring a permit
    /// times out, or a driver error if establishing a new connection fails.
    pub async fn get(&self) -> Result<PooledConnection<D::Connection>> {
        let permit =
            acquire_permit(&self.inner.semaphore, self.inner.config.acquire_timeout).await?;

        while let Some(mut entry) = self.inner.pop_valid_idle() {
            if !self.inner.config.test_before_acquire || entry.conn.is_healthy().await {
                return Ok(PooledConnection {
                    entry: Some(entry),
                    pool: Arc::clone(&self.inner),
                    _permit: permit,
                });
            }
            drop(entry.conn.close().await);
        }

        let conn = self.driver.connect(&self.url).await?;
        Ok(PooledConnection {
            entry: Some(IdleEntry::new(conn)),
            pool: Arc::clone(&self.inner),
            _permit: permit,
        })
    }

    /// Returns a snapshot of current pool statistics.
    #[must_use]
    pub fn stats(&self) -> PoolStats {
        self.inner.stats()
    }

    /// Closes and drops all currently idle connections in the pool.
    pub async fn close_idle(&self) {
        let drained: Vec<_> = {
            let mut queue = self
                .inner
                .idle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue.drain(..).collect()
        };
        for mut entry in drained {
            drop(entry.conn.close().await);
        }
    }
}

/// Dyn-erased URL-based async connection pool working with any registered [`Driver`].
#[derive(Clone, Debug)]
pub struct DynPool {
    driver: Arc<dyn Driver>,
    url: Arc<str>,
    inner: Arc<PoolInner<Box<dyn Connection>>>,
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
        Self {
            driver,
            url: url.into(),
            inner: Arc::new(PoolInner::new(config)),
        }
    }

    /// Acquires a pooled `Box<dyn Connection>`.
    ///
    /// # Errors
    /// Returns [`ErrorKind::PoolTimeout`](crate::ErrorKind::PoolTimeout) if acquiring a permit
    /// times out, or a driver error if establishing a new connection fails.
    pub async fn get(&self) -> Result<PooledConnection<Box<dyn Connection>>> {
        let permit =
            acquire_permit(&self.inner.semaphore, self.inner.config.acquire_timeout).await?;

        while let Some(mut entry) = self.inner.pop_valid_idle() {
            if !self.inner.config.test_before_acquire || entry.conn.is_healthy().await {
                return Ok(PooledConnection {
                    entry: Some(entry),
                    pool: Arc::clone(&self.inner),
                    _permit: permit,
                });
            }
            drop(entry.conn.close().await);
        }

        let conn = self.driver.connect(&self.url).await?;
        Ok(PooledConnection {
            entry: Some(IdleEntry::new(conn)),
            pool: Arc::clone(&self.inner),
            _permit: permit,
        })
    }

    /// Returns a snapshot of current pool statistics.
    #[must_use]
    pub fn stats(&self) -> PoolStats {
        self.inner.stats()
    }

    /// Closes and drops all currently idle connections in the pool.
    pub async fn close_idle(&self) {
        let drained: Vec<_> = {
            let mut queue = self
                .inner
                .idle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            queue.drain(..).collect()
        };
        for mut entry in drained {
            drop(entry.conn.close().await);
        }
    }
}

async fn acquire_permit(
    semaphore: &Arc<Semaphore>,
    timeout: Duration,
) -> Result<OwnedSemaphorePermit> {
    #[cfg(not(target_family = "wasm"))]
    {
        tokio::time::timeout(timeout, Arc::clone(semaphore).acquire_owned())
            .await
            .map_err(|_elapsed| {
                Error::pool_timeout(format!(
                    "timed out after {timeout:?} waiting for an available connection"
                ))
            })?
            .map_err(|_closed| Error::pool_timeout("connection pool closed"))
    }
    #[cfg(target_family = "wasm")]
    {
        let _ = timeout;
        Arc::clone(semaphore)
            .acquire_owned()
            .await
            .map_err(|_| Error::pool_timeout("connection pool closed"))
    }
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
        healthy: Arc<std::sync::atomic::AtomicBool>,
        closed: Arc<AtomicUsize>,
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
        healthy: Arc<std::sync::atomic::AtomicBool>,
        closed: Arc<AtomicUsize>,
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
            async move {
                Ok(TestTypedConn {
                    id,
                    healthy,
                    closed,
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
        let healthy = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let closed = Arc::new(AtomicUsize::new(0));
        let driver = TestTypedDriver {
            next_id: Arc::clone(&next_id),
            healthy: Arc::clone(&healthy),
            closed: Arc::clone(&closed),
        };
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
        let driver = TestTypedDriver {
            next_id: Arc::clone(&next_id),
            healthy: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            closed: Arc::new(AtomicUsize::new(0)),
        };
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
        let driver2 = TestTypedDriver {
            next_id: Arc::new(AtomicUsize::new(1)),
            healthy: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            closed: Arc::new(AtomicUsize::new(0)),
        };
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
        let unhealthy_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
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
        let driver = TestTypedDriver {
            next_id: Arc::clone(&next_id),
            healthy: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            closed: Arc::new(AtomicUsize::new(0)),
        };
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
}
