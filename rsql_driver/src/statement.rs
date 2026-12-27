use crate::schema::ResultSchema;
use indexmap::IndexMap;
use std::hash::Hash;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_STATEMENT_ID: AtomicU64 = AtomicU64::new(1);

/// An unbound, cheaply cloneable prepared statement handle.
///
/// A [`Statement`] carries a monotonic handle ID, the original SQL text, an optional
/// placeholder-rewritten SQL string, and the shared [`ResultSchema`]. Because it does not borrow
/// `&mut Connection`, callers can hold multiple live statements and execute them across any
/// physical connection checked out from a [`Pool`](crate::Pool) — each connection caches native
/// server/driver statement handles in its per-connection [`StatementCache`].
#[derive(Clone, Debug)]
pub struct Statement {
    id: u64,
    sql: Arc<str>,
    rewritten_sql: Option<Arc<str>>,
    schema: Arc<ResultSchema>,
}

impl Statement {
    /// Creates a new [`Statement`] handle with the given SQL text and result schema.
    #[must_use]
    pub fn new(sql: impl Into<Arc<str>>, schema: Arc<ResultSchema>) -> Self {
        Self {
            id: NEXT_STATEMENT_ID.fetch_add(1, Ordering::Relaxed),
            sql: sql.into(),
            rewritten_sql: None,
            schema,
        }
    }

    /// Creates a new [`Statement`] handle with both original and placeholder-rewritten SQL.
    #[must_use]
    pub fn with_rewritten_sql(
        sql: impl Into<Arc<str>>,
        rewritten_sql: impl Into<Arc<str>>,
        schema: Arc<ResultSchema>,
    ) -> Self {
        Self {
            id: NEXT_STATEMENT_ID.fetch_add(1, Ordering::Relaxed),
            sql: sql.into(),
            rewritten_sql: Some(rewritten_sql.into()),
            schema,
        }
    }

    /// Returns the unique handle identifier.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// Returns the original SQL text passed to `prepare`.
    #[must_use]
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Returns the placeholder-rewritten SQL if one was produced, or falls back to [`Self::sql`].
    #[must_use]
    pub fn effective_sql(&self) -> &str {
        self.rewritten_sql.as_deref().unwrap_or(&self.sql)
    }

    /// Returns the shared `Arc<str>` for [`Self::effective_sql`] (zero-allocation clone for worker
    /// thread drivers).
    #[must_use]
    pub const fn effective_sql_arc(&self) -> &Arc<str> {
        match &self.rewritten_sql {
            Some(rewritten) => rewritten,
            None => &self.sql,
        }
    }

    /// Returns the shared result column schema.
    #[must_use]
    pub const fn schema(&self) -> &Arc<ResultSchema> {
        &self.schema
    }
}

/// Returns `true` when `sql` may alter database schema or session state.
///
/// Statements such as `CREATE`, `ALTER`, `DROP`, `ATTACH`, `DETACH`, `RENAME`, `SET`, `USE`, or
/// `PRAGMA` return `true` so callers can invalidate per-connection statement/schema caches.
/// Pure DML, query, and transaction-control statements (`INSERT`, `UPDATE`, `DELETE`, `MERGE`,
/// `REPLACE`, `SELECT`, `WITH`, `VALUES`, `BEGIN`, `COMMIT`, `ROLLBACK`, `SAVEPOINT`, `RELEASE`)
/// return `false` in O(1) without heap allocation.
#[must_use]
pub fn may_invalidate_schema(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0usize;

    loop {
        while let Some(&b) = bytes.get(i) {
            if b.is_ascii_whitespace() {
                i += 1;
            } else {
                break;
            }
        }
        if bytes.get(i..i + 2) == Some(b"--") {
            i += 2;
            while let Some(&b) = bytes.get(i) {
                i += 1;
                if b == b'\n' {
                    break;
                }
            }
            continue;
        }
        if bytes.get(i..i + 2) == Some(b"/*") {
            i += 2;
            let mut depth = 1usize;
            while i + 1 < bytes.len() && depth > 0 {
                if bytes.get(i..i + 2) == Some(b"/*") {
                    depth += 1;
                    i += 2;
                } else if bytes.get(i..i + 2) == Some(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth > 0 {
                return true;
            }
            continue;
        }
        break;
    }

    let start = i;
    while let Some(&b) = bytes.get(i) {
        if b.is_ascii_alphanumeric() || b == b'_' {
            i += 1;
        } else {
            break;
        }
    }
    let Some(keyword) = sql.get(start..i) else {
        return true;
    };
    if keyword.is_empty() {
        return true;
    }

    !(keyword.eq_ignore_ascii_case("SELECT")
        || keyword.eq_ignore_ascii_case("INSERT")
        || keyword.eq_ignore_ascii_case("UPDATE")
        || keyword.eq_ignore_ascii_case("DELETE")
        || keyword.eq_ignore_ascii_case("MERGE")
        || keyword.eq_ignore_ascii_case("REPLACE")
        || keyword.eq_ignore_ascii_case("WITH")
        || keyword.eq_ignore_ascii_case("VALUES")
        || keyword.eq_ignore_ascii_case("EXPLAIN")
        || keyword.eq_ignore_ascii_case("BEGIN")
        || keyword.eq_ignore_ascii_case("START")
        || keyword.eq_ignore_ascii_case("COMMIT")
        || keyword.eq_ignore_ascii_case("END")
        || keyword.eq_ignore_ascii_case("ROLLBACK")
        || keyword.eq_ignore_ascii_case("SAVEPOINT")
        || keyword.eq_ignore_ascii_case("RELEASE")
        || keyword.eq_ignore_ascii_case("SHOW")
        || keyword.eq_ignore_ascii_case("DESCRIBE")
        || keyword.eq_ignore_ascii_case("DESC"))
}

/// Default per-connection statement cache capacity.
pub const DEFAULT_STATEMENT_CACHE_CAPACITY: usize = 128;

/// Bounded per-connection LRU cache for driver-native prepared statements and decoder plans.
///
/// Built on `IndexMap` (100% safe Rust, O(1) lookup, bounded memory).
#[derive(Debug)]
pub struct StatementCache<K, V> {
    capacity: usize,
    entries: IndexMap<K, V>,
}

impl<K: Eq + Hash, V> StatementCache<K, V> {
    /// Creates a new statement cache with the given maximum entry count (`0` disables caching).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: IndexMap::with_capacity(capacity.min(64)),
        }
    }

    /// Returns the configured maximum capacity.
    #[must_use]
    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the current number of cached statements.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no statements are cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Looks up a cached value by borrowed key and promotes it to most-recently-used.
    pub fn get<Q>(&mut self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        let idx = self.entries.get_index_of(key)?;
        let last = self.entries.len().saturating_sub(1);
        if idx != last {
            self.entries.move_index(idx, last);
        }
        self.entries.get_index(last).map(|(_, v)| v)
    }

    /// Looks up a cached value without updating LRU order.
    #[must_use]
    pub fn peek<Q>(&self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.entries.get(key)
    }

    /// Inserts a key/value pair, evicting the least-recently-used entry if at capacity.
    pub fn insert(&mut self, key: K, value: V) -> Option<V> {
        if self.capacity == 0 {
            return None;
        }
        if let Some(idx) = self.entries.get_index_of(&key) {
            let last = self.entries.len().saturating_sub(1);
            if idx != last {
                self.entries.move_index(idx, last);
            }
            return self.entries.insert(key, value);
        }
        if self.entries.len() >= self.capacity {
            let _ = self.entries.shift_remove_index(0);
        }
        self.entries.insert(key, value)
    }

    /// Removes a single cached statement by key, returning the previous value if present.
    pub fn remove<Q>(&mut self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.entries.shift_remove(key)
    }

    /// Clears all cached statements.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

impl<K: Eq + Hash, V> Default for StatementCache<K, V> {
    fn default() -> Self {
        Self::new(DEFAULT_STATEMENT_CACHE_CAPACITY)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_statement_cache_lru_eviction() {
        let mut cache = StatementCache::new(2);
        cache.insert("a".to_string(), 1);
        cache.insert("b".to_string(), 2);
        // Touch "a" so "b" becomes LRU
        assert_eq!(cache.get("a"), Some(&1));
        cache.insert("c".to_string(), 3);
        assert_eq!(cache.peek("b"), None);
        assert_eq!(cache.peek("a"), Some(&1));
        assert_eq!(cache.peek("c"), Some(&3));
    }

    #[test]
    fn test_statement_accessors_and_rewritten_sql() {
        let schema = ResultSchema::from_names(["id"]);
        let s1 = Statement::new("SELECT ? FROM t", Arc::clone(&schema));
        let s2 = Statement::with_rewritten_sql("SELECT ? FROM t", "SELECT $1 FROM t", schema);

        assert!(s2.id() > s1.id());
        assert_eq!(s1.sql(), "SELECT ? FROM t");
        assert_eq!(s1.effective_sql(), "SELECT ? FROM t");
        assert_eq!(s1.schema().len(), 1);

        assert_eq!(s2.sql(), "SELECT ? FROM t");
        assert_eq!(s2.effective_sql(), "SELECT $1 FROM t");
        assert_eq!(s2.schema().len(), 1);

        let cloned = s2.clone();
        assert_eq!(cloned.id(), s2.id());
    }

    #[test]
    fn test_statement_cache_edge_cases() {
        let default_cache: StatementCache<String, i32> = StatementCache::default();
        assert_eq!(default_cache.capacity(), DEFAULT_STATEMENT_CACHE_CAPACITY);
        assert!(default_cache.is_empty());
        assert_eq!(default_cache.len(), 0);

        // Capacity 0 disables caching.
        let mut disabled = StatementCache::new(0);
        assert_eq!(disabled.insert("k".to_string(), 1), None);
        assert!(disabled.is_empty());
        assert_eq!(disabled.get("k"), None);

        // Updating existing entries (both non-last and last positions) & clear.
        let mut cache = StatementCache::new(3);
        assert_eq!(cache.insert("a".to_string(), 1), None);
        assert_eq!(cache.insert("b".to_string(), 2), None);
        assert_eq!(cache.len(), 2);
        assert!(!cache.is_empty());

        // Get on already-MRU item and missing item.
        assert_eq!(cache.get("b"), Some(&2));
        assert_eq!(cache.get("missing"), None);

        // Update non-MRU item ("a") -> moves to MRU and returns previous value.
        assert_eq!(cache.insert("a".to_string(), 10), Some(1));
        assert_eq!(cache.peek("a"), Some(&10));
        // Update MRU item ("a") in place.
        assert_eq!(cache.insert("a".to_string(), 11), Some(10));
        assert_eq!(cache.peek("a"), Some(&11));

        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.len(), 0);

        cache.insert("x".to_string(), 9);
        assert_eq!(cache.remove("x"), Some(9));
        assert_eq!(cache.remove("x"), None);
    }

    #[test]
    fn test_may_invalidate_schema() {
        assert!(!may_invalidate_schema("SELECT 1"));
        assert!(!may_invalidate_schema(
            "  -- comment\n  INSERT INTO t VALUES (1)"
        ));
        assert!(!may_invalidate_schema(
            "/* outer /* inner */ */ UPDATE t SET a = 1"
        ));
        assert!(!may_invalidate_schema(
            "WITH cte AS (SELECT 1) SELECT * FROM cte"
        ));
        assert!(!may_invalidate_schema("BEGIN"));
        assert!(!may_invalidate_schema("COMMIT"));
        assert!(may_invalidate_schema("CREATE TABLE t (id INT)"));
        assert!(may_invalidate_schema("  ALTER TABLE t ADD COLUMN b TEXT"));
        assert!(may_invalidate_schema("-- ddl\nDROP TABLE t"));
        assert!(may_invalidate_schema("PRAGMA journal_mode=WAL"));
        assert!(may_invalidate_schema("/* unterminated comment SELECT 1"));
        assert!(may_invalidate_schema("   "));
    }
}
