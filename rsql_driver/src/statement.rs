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

fn skip_ws_and_comments(bytes: &[u8], i: &mut usize, on_hash_line: &mut bool) -> bool {
    loop {
        while let Some(&b) = bytes.get(*i) {
            if b.is_ascii_whitespace() {
                if b == b'\n' {
                    *on_hash_line = false;
                }
                *i += 1;
            } else {
                break;
            }
        }
        if bytes.get(*i..*i + 2) == Some(b"--") {
            // MySQL only treats `--` as a line comment when followed by whitespace/EOF,
            // whereas PostgreSQL and SQLite do not; fail closed when non-whitespace follows.
            if bytes.get(*i + 2).is_some_and(|b| !b.is_ascii_whitespace()) {
                return false;
            }
            *i += 2;
            while let Some(&b) = bytes.get(*i) {
                *i += 1;
                if b == b'\n' {
                    *on_hash_line = false;
                    break;
                }
                if b == b'\r' {
                    // PostgreSQL terminates `--` comments at `\r`, whereas SQLite and MySQL
                    // only terminate them at `\n`; fail closed on bare `\r` (not `\r\n`).
                    if bytes.get(*i) == Some(&b'\n') {
                        *i += 1;
                        *on_hash_line = false;
                        break;
                    }
                    return false;
                }
            }
            continue;
        }
        if bytes.get(*i..*i + 2) == Some(b"/*") {
            // MySQL (`/*!...*/`) and MariaDB (`/*M!...*/`) execute SQL inside conditional comments.
            if bytes.get(*i + 2) == Some(&b'!')
                || bytes
                    .get(*i + 2..*i + 4)
                    .is_some_and(|tag| tag.eq_ignore_ascii_case(b"M!"))
            {
                return false;
            }
            *i += 2;
            let mut closed = false;
            while *i + 1 < bytes.len() {
                if bytes.get(*i..*i + 2) == Some(b"/*") {
                    // Nested block comments are dialect-dependent (PostgreSQL nests them;
                    // MySQL and SQLite close at the first `*/`), so fail closed.
                    return false;
                }
                if bytes.get(*i..*i + 2) == Some(b"*/") {
                    *i += 2;
                    closed = true;
                    break;
                }
                if *on_hash_line && matches!(bytes.get(*i), Some(b'\n' | b'\r')) {
                    // A block comment started after `#` that spans a newline would be
                    // ignored by MySQL (`#` ends at `\n`), desynchronizing lexing.
                    return false;
                }
                *i += 1;
            }
            if !closed {
                return false;
            }
            continue;
        }
        return true;
    }
}

fn has_line_break(bytes: &[u8], start: usize, end: usize) -> bool {
    bytes
        .get(start..end)
        .is_some_and(|slice| slice.contains(&b'\n') || slice.contains(&b'\r'))
}

fn skip_single_quoted(bytes: &[u8], i: &mut usize) -> bool {
    *i += 1;
    while let Some(&b) = bytes.get(*i) {
        if b == b'\'' {
            *i += 1;
            if bytes.get(*i) == Some(&b'\'') {
                *i += 1;
                continue;
            }
            return true;
        }
        if b == b'\\' {
            match bytes.get(*i + 1) {
                Some(&b'\\') => {
                    *i += 2;
                    continue;
                }
                // Backslash-escaped quotes are dialect-dependent (MySQL vs ANSI SQL);
                // conservatively fail so cache invalidation cannot be bypassed.
                Some(&b'\'') => return false,
                _ => {}
            }
        }
        *i += 1;
    }
    false
}

fn skip_double_quoted(bytes: &[u8], i: &mut usize) -> bool {
    *i += 1;
    while let Some(&b) = bytes.get(*i) {
        if b == b'"' {
            *i += 1;
            if bytes.get(*i) == Some(&b'"') {
                *i += 1;
                continue;
            }
            return true;
        }
        if b == b'\\' {
            match bytes.get(*i + 1) {
                Some(&b'\\') => {
                    *i += 2;
                    continue;
                }
                // Without ANSI_QUOTES, MySQL treats `"..."` as a string literal with `\"` escapes.
                Some(&b'"') => return false,
                _ => {}
            }
        }
        *i += 1;
    }
    false
}

fn skip_bracketed(bytes: &[u8], i: &mut usize) -> bool {
    *i += 1;
    while let Some(&b) = bytes.get(*i) {
        match b {
            b']' => {
                *i += 1;
                return true;
            }
            // SQLite treats `[...]` as a delimited identifier where quotes, comments,
            // semicolons, and nested brackets are literal characters rather than SQL syntax.
            b'\'' | b'"' | b'`' | b';' | b'$' | b'#' | b'[' => return false,
            b'-' if bytes.get(*i + 1) == Some(&b'-') => return false,
            b'/' if bytes.get(*i + 1) == Some(&b'*') => return false,
            _ => *i += 1,
        }
    }
    false
}

fn delimited_body_is_ambiguous(
    body: &[u8],
    check_into: bool,
    on_hash_line: bool,
    extra_delim: u8,
) -> bool {
    let mut k = 0usize;
    while let Some(&b) = body.get(k) {
        match b {
            // Fail closed when a dialect-dependent delimited span contains syntax tokens
            // or `INTO` that could hide statements or desync lexing in other dialects.
            b';' | b'\'' | b'"' | b'[' | b'#' | b'\\' => return true,
            b if b == extra_delim => return true,
            b'\n' | b'\r' if on_hash_line => return true,
            b'-' if body.get(k + 1) == Some(&b'-') => return true,
            b'/' if body.get(k + 1) == Some(&b'*') => return true,
            _ if check_into && (b.is_ascii_alphabetic() || b == b'_') => {
                let start = k;
                while body
                    .get(k)
                    .is_some_and(|&c| c.is_ascii_alphanumeric() || c == b'_')
                {
                    k += 1;
                }
                if body
                    .get(start..k)
                    .is_some_and(|w| w.eq_ignore_ascii_case(b"INTO"))
                {
                    return true;
                }
                continue;
            }
            _ => {}
        }
        k += 1;
    }
    false
}

fn skip_backtick_ident(bytes: &[u8], i: &mut usize, check_into: bool, on_hash_line: bool) -> bool {
    let body_start = *i + 1;
    let mut pos = body_start;
    while let Some(&b) = bytes.get(pos) {
        if b == b'`' {
            if bytes.get(pos + 1) == Some(&b'`') {
                pos += 2;
                continue;
            }
            let Some(body) = bytes.get(body_start..pos) else {
                return false;
            };
            if delimited_body_is_ambiguous(body, check_into, on_hash_line, b'$') {
                return false;
            }
            *i = pos + 1;
            return true;
        }
        pos += 1;
    }
    false
}

fn skip_dollar_quoted(
    bytes: &[u8],
    i: &mut usize,
    check_into: bool,
    on_hash_line: bool,
) -> Option<bool> {
    let mut j = *i + 1;
    let tag_end = if bytes.get(j) == Some(&b'$') {
        j + 1
    } else if bytes
        .get(j)
        .is_some_and(|&b| b.is_ascii_alphabetic() || b == b'_' || b >= 0x80)
    {
        j += 1;
        while bytes
            .get(j)
            .is_some_and(|&b| b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80)
        {
            j += 1;
        }
        if bytes.get(j) == Some(&b'$') {
            j + 1
        } else {
            return None;
        }
    } else {
        return None;
    };

    let tag = bytes.get(*i..tag_end)?;
    let mut pos = tag_end;
    while pos + tag.len() <= bytes.len() {
        if bytes.get(pos..pos + tag.len()) == Some(tag) {
            let body = bytes.get(tag_end..pos)?;
            if delimited_body_is_ambiguous(body, check_into, on_hash_line, b'`') {
                return Some(false);
            }
            *i = pos + tag.len();
            return Some(true);
        }
        pos += 1;
    }
    Some(false)
}

fn read_ident<'a>(sql: &'a str, bytes: &[u8], i: &mut usize) -> &'a str {
    let start = *i;
    while let Some(&b) = bytes.get(*i) {
        if b.is_ascii_alphanumeric() || b == b'_' {
            *i += 1;
        } else {
            break;
        }
    }
    sql.get(start..*i).unwrap_or_default()
}

const fn is_safe_leading_keyword(keyword: &str) -> bool {
    keyword.eq_ignore_ascii_case("SELECT")
        || keyword.eq_ignore_ascii_case("INSERT")
        || keyword.eq_ignore_ascii_case("UPDATE")
        || keyword.eq_ignore_ascii_case("DELETE")
        || keyword.eq_ignore_ascii_case("MERGE")
        || keyword.eq_ignore_ascii_case("REPLACE")
        || keyword.eq_ignore_ascii_case("WITH")
        || keyword.eq_ignore_ascii_case("VALUES")
        || keyword.eq_ignore_ascii_case("BEGIN")
        || keyword.eq_ignore_ascii_case("START")
        || keyword.eq_ignore_ascii_case("SAVEPOINT")
        || keyword.eq_ignore_ascii_case("RELEASE")
        || keyword.eq_ignore_ascii_case("SHOW")
        || keyword.eq_ignore_ascii_case("DESCRIBE")
        || keyword.eq_ignore_ascii_case("DESC")
}

#[derive(Clone, Copy)]
enum WithDmlState {
    None,
    DmlStart,
    AfterDmlKeyword,
}

struct IntoTracker {
    check_into: bool,
    allow_with_dml: bool,
    paren_depth: usize,
    dml_state: WithDmlState,
}

impl IntoTracker {
    const fn new(keyword: &str) -> Self {
        let is_with = keyword.eq_ignore_ascii_case("WITH");
        Self {
            check_into: is_with || keyword.eq_ignore_ascii_case("SELECT"),
            allow_with_dml: is_with,
            paren_depth: 0,
            dml_state: WithDmlState::None,
        }
    }

    const fn reset_dml(&mut self) {
        self.dml_state = WithDmlState::None;
    }

    const fn on_open_paren(&mut self, on_hash_line: bool) {
        self.paren_depth += 1;
        self.dml_state = if self.allow_with_dml && !on_hash_line && self.paren_depth == 1 {
            WithDmlState::DmlStart
        } else {
            WithDmlState::None
        };
    }

    const fn on_close_paren(&mut self, on_hash_line: bool) {
        let closed_top_level = self.paren_depth == 1;
        self.paren_depth = self.paren_depth.saturating_sub(1);
        self.dml_state = if self.allow_with_dml && !on_hash_line && closed_top_level {
            WithDmlState::DmlStart
        } else {
            WithDmlState::None
        };
    }

    const fn on_ident(&mut self, ident: &str, on_hash_line: bool) -> bool {
        if !self.check_into {
            return false;
        }
        if ident.eq_ignore_ascii_case("INTO") {
            let invalidates = !matches!(self.dml_state, WithDmlState::AfterDmlKeyword);
            self.dml_state = WithDmlState::None;
            return invalidates;
        }
        if matches!(self.dml_state, WithDmlState::DmlStart)
            && !on_hash_line
            && (ident.eq_ignore_ascii_case("INSERT")
                || ident.eq_ignore_ascii_case("REPLACE")
                || ident.eq_ignore_ascii_case("MERGE"))
        {
            self.dml_state = WithDmlState::AfterDmlKeyword;
        } else {
            if self.allow_with_dml && self.paren_depth == 0 && ident.eq_ignore_ascii_case("SELECT")
            {
                self.allow_with_dml = false;
            }
            self.dml_state = WithDmlState::None;
        }
        false
    }
}

/// Returns `true` when `sql` may alter database schema or session state.
///
/// Statements such as `CREATE`, `ALTER`, `DROP`, `ATTACH`, `DETACH`, `RENAME`, `SET`, `USE`,
/// `PRAGMA`, `ROLLBACK` (which can undo transactional DDL), `COMMIT` and `END` (which can drop
/// `ON COMMIT DROP` temporary tables or roll back an aborted transaction in `PostgreSQL`),
/// `EXPLAIN` (such as `EXPLAIN ANALYZE CREATE TABLE ... AS`), `SELECT ... INTO` (including via
/// `WITH`), multi-statement SQL (a semicolon outside literals/identifiers/comments followed by
/// another token), and dialect-ambiguous lexing constructs (such as MySQL `/*!...*/` executable
/// comments, nested `/* /* */ */` block comments, bare `\r` in `--` comments, backslash-escaped
/// quotes, MySQL `#` comments crossing newlines via quotes/comments, SQLite `[...]` identifiers
/// containing delimiters, backtick-quoted spans containing delimiters/`INTO`, or dollar-quoted
/// bodies containing delimiters/`INTO`) conservatively return `true` so callers can invalidate
/// per-connection statement/schema caches.
/// Single-statement DML, query, and non-invalidating transaction-control statements (`INSERT`,
/// `UPDATE`, `DELETE`, `MERGE`, `REPLACE`, `SELECT`, `WITH`, `VALUES`, `BEGIN`, `START`,
/// `SAVEPOINT`, `RELEASE`, `SHOW`, `DESCRIBE`, `DESC`) return `false` in a single allocation-free
/// linear scan.
#[must_use]
pub fn may_invalidate_schema(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0usize;
    let mut on_hash_line = false;

    if !skip_ws_and_comments(bytes, &mut i, &mut on_hash_line) {
        return true;
    }

    let keyword = read_ident(sql, bytes, &mut i);
    if keyword.is_empty() || !is_safe_leading_keyword(keyword) {
        return true;
    }

    let mut tracker = IntoTracker::new(keyword);

    while i < bytes.len() {
        if !skip_ws_and_comments(bytes, &mut i, &mut on_hash_line) {
            return true;
        }
        let Some(&b) = bytes.get(i) else {
            break;
        };
        match b {
            b';' => {
                i += 1;
                if !skip_ws_and_comments(bytes, &mut i, &mut on_hash_line) {
                    return true;
                }
                if i < bytes.len() {
                    return true;
                }
                break;
            }
            b'(' => {
                tracker.on_open_paren(on_hash_line);
                i += 1;
            }
            b')' => {
                tracker.on_close_paren(on_hash_line);
                i += 1;
            }
            b'\'' => {
                tracker.reset_dml();
                let start = i;
                if !skip_single_quoted(bytes, &mut i)
                    || (on_hash_line && has_line_break(bytes, start, i))
                {
                    return true;
                }
            }
            b'"' => {
                tracker.reset_dml();
                let start = i;
                if !skip_double_quoted(bytes, &mut i)
                    || (on_hash_line && has_line_break(bytes, start, i))
                {
                    return true;
                }
            }
            b'`' => {
                tracker.reset_dml();
                if !skip_backtick_ident(bytes, &mut i, tracker.check_into, on_hash_line) {
                    return true;
                }
            }
            b'[' => {
                tracker.reset_dml();
                let start = i;
                if !skip_bracketed(bytes, &mut i)
                    || (on_hash_line && has_line_break(bytes, start, i))
                {
                    return true;
                }
            }
            b'#' => {
                tracker.reset_dml();
                on_hash_line = true;
                i += 1;
            }
            b'$' => {
                tracker.reset_dml();
                match skip_dollar_quoted(bytes, &mut i, tracker.check_into, on_hash_line) {
                    Some(true) => {}
                    Some(false) => return true,
                    None => i += 1,
                }
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let ident = read_ident(sql, bytes, &mut i);
                if tracker.on_ident(ident, on_hash_line) {
                    return true;
                }
            }
            _ => {
                tracker.reset_dml();
                i += 1;
            }
        }
    }

    false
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
        assert_eq!(s1.effective_sql_arc().as_ref(), s1.sql());
        assert_eq!(s1.effective_sql(), "SELECT ? FROM t");
        assert_eq!(s1.schema().len(), 1);

        assert_eq!(s2.sql(), "SELECT ? FROM t");
        assert_eq!(s2.effective_sql(), "SELECT $1 FROM t");
        assert_eq!(s2.effective_sql_arc().as_ref(), s2.effective_sql());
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
    fn test_literal_backslashes_do_not_invalidate_schema() {
        assert!(!may_invalidate_schema(r"SELECT 'a\nb'"));
        assert!(!may_invalidate_schema(r#"SELECT "a\b" FROM t"#));
    }

    #[test]
    fn test_may_invalidate_schema() {
        let non_invalidating = [
            "SELECT 1",
            "  -- comment\n  INSERT INTO t VALUES (1)",
            "/* comment */ UPDATE t SET a = 1",
            "WITH cte AS (SELECT 1) SELECT * FROM cte",
            "BEGIN",
            "START TRANSACTION",
            "SAVEPOINT sp1",
            "RELEASE SAVEPOINT sp1",
            "SELECT CASE WHEN 1 = 1 THEN 'a' ELSE 'b' END",
            "SELECT 1;",
            "SELECT 1;  -- trailing comment\n",
            "SELECT 1; /* trailing */ ",
            "SELECT ';' FROM t;",
            "SELECT 'O''Brien;x' FROM t",
            r"SELECT 'esc\\;ok' FROM t",
            r#"SELECT "col;name", "a""b", "esc\\ok" FROM t"#,
            "SELECT $$hello$$ FROM t",
            "SELECT $tag$hello world$tag$ FROM t",
            "SELECT $é$hello$é$ FROM t",
            "SELECT $tag$point_into_here$tag$ FROM t",
            "SELECT $1, $2, $bad_no_close FROM t WHERE id = $1",
            "SELECT 'INTO' AS into_col FROM t",
            r#"SELECT "into" FROM t"#,
            "WITH cte AS (SELECT 1) INSERT INTO t SELECT * FROM cte",
            "SELECT doc #> '{a}' FROM t",
            "SELECT doc #>> '{a,b}' FROM t WHERE id = $1",
            "SELECT doc #> '{a}'\nFROM t WHERE id = $1",
            "SELECT doc # /* inline */\nFROM t",
            "SELECT 1 # -- inline\nFROM t",
            "SELECT arr[1] FROM t",
            "SELECT arr[1:3], [col_name] FROM [my_table]",
            "SELECT ARRAY[1, 2, 3] FROM t",
            "SELECT 1 --",
        ];
        for sql in non_invalidating {
            assert!(!may_invalidate_schema(sql), "expected safe: {sql}");
        }

        let invalidating = [
            "CREATE TABLE t (id INT)",
            "  ALTER TABLE t ADD COLUMN b TEXT",
            "-- ddl\nDROP TABLE t",
            "PRAGMA journal_mode=WAL",
            "/* unterminated comment SELECT 1",
            "   ",
            "BEGIN; ALTER TABLE t ADD COLUMN c TEXT; COMMIT;",
            "SELECT 1; DROP TABLE t; CREATE TABLE t (a INT, b TEXT);",
            "SELECT 1; SELECT 2",
            "SELECT 1;;",
            "SELECT $tag$ ' $tag$; DROP TABLE t",
            "SELECT * INTO new_t FROM old_t",
            "SELECT a, b INTO TEMP TABLE new_t FROM old_t",
            "WITH cte AS (SELECT 1) SELECT * INTO new_t FROM cte",
            "COMMIT",
            "COMMIT WORK",
            "COMMIT TRANSACTION",
            "  /* commit */ commit;",
            "END",
            "END WORK",
            "END TRANSACTION",
            "  -- end tx\n  end;",
            "ROLLBACK",
            "ROLLBACK WORK",
            "ROLLBACK TO SAVEPOINT sp1",
            "  /* undo ddl */ rollback;",
            "EXPLAIN SELECT 1",
            "EXPLAIN ANALYZE SELECT * INTO new_t FROM old_t",
            "EXPLAIN ANALYZE CREATE TABLE t2 AS SELECT 1",
            "EXPLAIN ANALYZE CREATE MATERIALIZED VIEW mv AS SELECT 1",
            "SELECT 'unterminated",
            r#"SELECT "unterminated"#,
            "SELECT $$unterminated",
            "SELECT 1; /* unterminated",
            r"SELECT 'it\'s'; DROP TABLE t; SELECT 'ok\'s'",
            r#"SELECT "it\"s"; DROP TABLE t; SELECT "ok\"s""#,
            // MySQL / MariaDB executable conditional comments
            "/*!50000 ALTER TABLE t ADD COLUMN b INT; */ SELECT 1",
            "SELECT * /*!50000 INTO OUTFILE '/tmp/x' */ FROM t",
            "/*M!100301 ALTER TABLE t ADD COLUMN b INT; */ SELECT 1",
            // Nested block comments (dialect-dependent termination between PostgreSQL and MySQL/SQLite)
            "/* outer /* inner */ */ UPDATE t SET a = 1",
            "SELECT 1 /* /* */; ALTER TABLE t ADD COLUMN b INT; -- */",
            "/* /* */ ALTER TABLE t ADD COLUMN b INT; -- */ SELECT 1",
            // Non-whitespace `--` (not a comment in MySQL)
            "SELECT 1 --1; ALTER TABLE t ADD COLUMN b INT",
            // MySQL `#` line comments hiding quotes/comments/INSERT across newlines
            "SELECT 1 # '\n; ALTER TABLE t ADD COLUMN b INT; -- '",
            "SELECT 1 # \"\n; ALTER TABLE t ADD COLUMN b INT; -- \"",
            "SELECT 1 # `\n; ALTER TABLE t ADD COLUMN b INT; -- `",
            "SELECT 1 # /*\n; ALTER TABLE t ADD COLUMN b INT; -- */",
            "SELECT 1 # [\n; ALTER TABLE t ADD COLUMN b INT; -- ]",
            "SELECT 1 # $$\n$$",
            "SELECT * # INSERT\nINTO new_t FROM old_t",
            // SQLite `[bracket]` delimited identifiers containing delimiters or unterminated
            "SELECT [a'b] FROM t; ALTER TABLE t ADD COLUMN b INT; -- '",
            r#"SELECT [a"b] FROM t; ALTER TABLE t ADD COLUMN b INT; -- ""#,
            "SELECT [a`b] FROM t; ALTER TABLE t ADD COLUMN b INT; -- `",
            "SELECT [a--b]; ALTER TABLE t ADD COLUMN b INT",
            "SELECT [a/*b] FROM t; ALTER TABLE t ADD COLUMN b INT; -- */",
            "SELECT [a$x$b] FROM t; ALTER TABLE t ADD COLUMN b INT; -- $x$",
            "SELECT [a#b] FROM t; ALTER TABLE t ADD COLUMN b INT",
            "SELECT [a;b] FROM t",
            "SELECT [a[b] FROM t; ALTER TABLE t ADD COLUMN b INT; -- ]",
            "SELECT [unterminated",
            // Dialect-dependent `$tag$` tokens and non-ASCII PostgreSQL tags
            "SELECT 1 AS $x$; ALTER TABLE t ADD COLUMN b INT; -- $x$",
            "SELECT $x$, 'foo$x$'; ALTER TABLE t ADD COLUMN b INT; -- '",
            "SELECT $x$ -- $x$'\n; ALTER TABLE t ADD COLUMN b INT; -- '",
            "SELECT $x$ /* $x$ */ FROM t",
            "SELECT * $x$ INTO new_t FROM old_t -- $x$",
            "SELECT $é$ ' $é$; DROP TABLE t; -- '",
            "SELECT $é$ok$é$; DROP TABLE t",
            "SELECT $$a; b$$ FROM t",
            "SELECT $tag$a; 'b'$tag$ FROM t",
        ];
        for sql in invalidating {
            assert!(may_invalidate_schema(sql), "expected invalidating: {sql}");
        }
    }

    #[test]
    fn test_may_invalidate_schema_cr_and_into_positions() {
        let non_invalidating = [
            // Valid CRLF line endings in `--` comments and after `#`
            "SELECT 1 -- comment\r\nFROM t",
            "SELECT 1 --\r\nFROM t",
            "  -- leading comment\r\nSELECT 1",
            "SELECT doc #> '{a}'\r\nFROM t WHERE id = $1",
            "SELECT 1 # -- inline\r\nFROM t",
            // Valid `WITH` statements with CTE or outer `INSERT`/`REPLACE`/`MERGE INTO`
            "WITH cte AS (SELECT 1) INSERT INTO t SELECT * FROM cte",
            "WITH cte AS (SELECT 1) REPLACE INTO t SELECT * FROM cte",
            "WITH cte AS (SELECT 1) MERGE INTO t USING cte ON t.id = cte.id WHEN MATCHED THEN UPDATE SET a = 1",
            "WITH cte AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM cte",
            "WITH cte AS (MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = 1 RETURNING *) SELECT * FROM cte",
            "WITH cte AS MATERIALIZED (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM cte",
            "WITH a AS (INSERT INTO t1 VALUES (1) RETURNING *), b AS (INSERT INTO t2 SELECT * FROM a RETURNING *) SELECT * FROM b",
            "WITH cte(a) AS (SELECT 1) INSERT INTO t SELECT * FROM cte",
        ];
        for sql in non_invalidating {
            assert!(!may_invalidate_schema(sql), "expected safe: {sql}");
        }

        let invalidating = [
            // Bare `\r` in `--` comments is dialect-ambiguous (PostgreSQL ends comment, SQLite/MySQL do not)
            "SELECT * -- x\rINTO TEMP new_t FROM old_t",
            "SELECT 1 -- x\r; DROP TABLE t",
            "SELECT 1 -- x\r'\n; ALTER TABLE t ADD COLUMN b INT; -- '",
            "  -- leading\rDROP TABLE t",
            "SELECT 1 -- trailing\r",
            // Bare `\r` does not terminate MySQL `#` comments
            "SELECT 1 # a\r'foo\n; ALTER TABLE t ADD COLUMN b INT; -- '",
            "SELECT * # a\rINSERT\nINTO new_t FROM old_t",
            "WITH cte AS (SELECT 1) # a\r(INSERT\nINTO new_t FROM cte)",
            // Unreserved `insert`/`replace`/`merge` identifiers must not suppress `SELECT ... INTO`
            "SELECT 1 AS insert INTO TEMP new_t",
            "SELECT 1 AS replace INTO TEMP new_t",
            "SELECT 1 AS merge INTO TEMP new_t",
            "SELECT replace INTO new_t FROM old_t",
            "SELECT (1) insert INTO TEMP new_t",
            "WITH cte AS (SELECT 1 AS merge) SELECT merge INTO new_t FROM cte",
            "WITH cte AS (SELECT 1 AS insert) SELECT insert INTO TEMP new_t FROM cte",
            "WITH cte AS (SELECT 1) SELECT (1) insert INTO TEMP new_t FROM cte",
            "WITH cte AS (SELECT 1) SELECT (1) replace INTO TEMP new_t FROM cte",
            "WITH cte AS (SELECT 1) SELECT (1) merge INTO TEMP new_t FROM cte",
            "WITH cte AS (SELECT 1) (SELECT (1) insert INTO TEMP new_t FROM cte)",
            "WITH a AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * INTO new_t FROM a",
            "WITH a AS (INSERT INTO t VALUES (1) RETURNING *) SELECT (1) insert INTO new_t FROM a",
        ];
        for sql in invalidating {
            assert!(may_invalidate_schema(sql), "expected invalidating: {sql}");
        }
    }

    #[test]
    fn test_may_invalidate_schema_backticks() {
        let non_invalidating = [
            "SELECT `create` FROM `drop`",
            "SELECT `col_name`, `a``b`, `into_col` FROM `my_table`",
            "INSERT INTO `into` VALUES (1)",
        ];
        for sql in non_invalidating {
            assert!(!may_invalidate_schema(sql), "expected safe: {sql}");
        }

        let invalidating = [
            // Dialect-dependent backtick spans (custom operator character in PostgreSQL)
            "SELECT 1 -` 1; CREATE TABLE t(x INT); SELECT 1 -` 2",
            "SELECT 1 -` 1 INTO TEMP new_t FROM old_t -` 2",
            "SELECT 1 -` 'a' -` 2",
            "SELECT 1 -` -- comment\n -` 2",
            "SELECT 1 -` /* comment */ -` 2",
            "SELECT 1 -` $x$foo$x$ -` 2",
            "SELECT a -` b FROM t",
            "SELECT `col;name` FROM t",
        ];
        for sql in invalidating {
            assert!(may_invalidate_schema(sql), "expected invalidating: {sql}");
        }
    }
}
