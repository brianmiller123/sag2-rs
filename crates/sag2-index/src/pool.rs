//! Read-only connection pool with the reference LRU and epoch semantics
//! (`sag2.py:466-549`, `sag2.py:551-565`).
//!
//! Python keeps one reader connection per worker thread, each with its own
//! `OrderedDict` cache and its own `(PRAGMA data_version, total_changes)` epoch.
//! The Rust pool keeps the same shape: `workers` independent read-only
//! connections, each with its own LRU, dispatched round-robin.  Because the
//! cache only memoises a pure function of the query, `workers = 1` and
//! `workers = 8` must return identical hits (tested in `tests/gate_a.rs`).
//!
//! The connections are opened lazily.  [`QueryPool::new`] is infallible and does
//! no I/O, so a builder entry point — which never queries — does not pay for a
//! reader pool it never uses.  [`QueryPool::warm`] is the only place a reader
//! can fail to open, and the read-only open entry points call it before
//! returning; a query against a cold, broken pool reports the failure as
//! [`QueryError::Pool`] instead.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use sag2_core::quote_term;

use crate::open::OpenError;
use crate::py312;
use crate::retrieve::{
    decode_idfs, materialize, pruned_sql, quoted_phrases, rank_rows, run_query, top_idf_indices,
    Hit, QueryError, RankedRow, BASE_SQL, SAG_STATS_SQL,
};

/// `sag2.py:35` `QUERY_WORKERS`.
pub const QUERY_WORKERS: usize = 8;

/// `sag2.py:36` `QUERY_CACHE_ENTRIES`.
pub const QUERY_CACHE_ENTRIES: usize = 256;

/// `frequency`'s statement (`sag2.py:582-591`).
const FREQUENCY_SQL: &str = "SELECT COUNT(*) FROM chunk_fts WHERE chunk_fts MATCH ?";

/// `has_match`'s statement (`sag2.py:444-452`).
const HAS_MATCH_SQL: &str = "SELECT rowid FROM chunk_fts WHERE chunk_fts MATCH ? \
                             AND rowid NOT IN (SELECT value FROM json_each(?)) LIMIT 1";

/// The read-snapshot probe (`sag2.py:470-476`).
const DATA_VERSION_SQL: &str = "PRAGMA data_version";

/// Read-path parallelism and cache size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueryOptions {
    /// Number of read-only connections; clamped to at least one.
    pub workers: usize,
    /// `QUERY_CACHE_ENTRIES` per connection.
    pub cache_entries: usize,
}

impl Default for QueryOptions {
    fn default() -> Self {
        QueryOptions {
            workers: QUERY_WORKERS,
            cache_entries: QUERY_CACHE_ENTRIES,
        }
    }
}

/// `(expression, sorted excluded ids, limit, term)` (`sag2.py:499`).
type CacheKey = (String, Vec<i64>, usize, Option<String>);

/// A bounded LRU over `(i64, f64)` ranking lists.
///
/// `entries` owns the lists; `recency` records use order, oldest first.  A hit
/// moves its list out (a miss computes one), the caller consumes it, and
/// [`put`](QueryCache::put) hands it back, so neither path clones the vector.
struct QueryCache {
    capacity: usize,
    entries: HashMap<CacheKey, Vec<(i64, f64)>>,
    recency: VecDeque<CacheKey>,
}

impl QueryCache {
    fn new(capacity: usize) -> Self {
        QueryCache {
            capacity,
            entries: HashMap::new(),
            recency: VecDeque::new(),
        }
    }

    /// Move the cached list out and forget its recency slot.
    fn take(&mut self, key: &CacheKey) -> Option<Vec<(i64, f64)>> {
        let value = self.entries.remove(key)?;
        self.recency.retain(|candidate| candidate != key);
        Some(value)
    }

    fn put(&mut self, key: CacheKey, value: Vec<(i64, f64)>) {
        if self.capacity == 0 {
            return;
        }
        if self.entries.insert(key.clone(), value).is_some() {
            self.recency.retain(|candidate| candidate != &key);
        }
        self.recency.push_back(key);
        while self.entries.len() > self.capacity {
            let Some(oldest) = self.recency.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.recency.clear();
    }
}

struct Reader {
    db: Connection,
    epoch: Option<(i64, u64)>,
    cache: QueryCache,
    rank_stats: HashMap<String, Vec<u8>>,
}

impl Reader {
    fn open(path: &Path, cache_entries: usize) -> Result<Self, OpenError> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        // `_initialize_queries` (`sag2.py:424-425`) for every connection.
        db.execute_batch("PRAGMA mmap_size=2147483648")?;
        register_rank(&db)?;
        Ok(Reader {
            db,
            epoch: None,
            cache: QueryCache::new(cache_entries),
            rank_stats: HashMap::new(),
        })
    }

    fn data_version(&self) -> Result<i64, rusqlite::Error> {
        let mut statement = self.db.prepare_cached(DATA_VERSION_SQL)?;
        statement.query_row([], |row| row.get(0))
    }

    fn retrieve(
        &mut self,
        expression: &str,
        excluded: &[i64],
        excluded_json: &str,
        limit: usize,
        term: Option<&str>,
    ) -> Result<Vec<Hit>, QueryError> {
        let key = self.cache_key(expression, excluded, limit, term);
        self.in_snapshot(move |reader| {
            reader.refresh_epoch()?;
            let ranked = match reader.cache.take(&key) {
                Some(cached) => cached,
                None => reader.rank(expression, excluded_json, limit, term)?,
            };
            let hits = materialize(&reader.db, &ranked)?;
            reader.cache.put(key, ranked);
            Ok(hits)
        })
    }

    /// [`retrieve`](Self::retrieve) without the row body (`retrieve.rs` Q-1).
    fn retrieve_rows(
        &mut self,
        expression: &str,
        excluded: &[i64],
        excluded_json: &str,
        limit: usize,
        term: Option<&str>,
    ) -> Result<Vec<RankedRow>, QueryError> {
        let key = self.cache_key(expression, excluded, limit, term);
        self.in_snapshot(move |reader| {
            reader.refresh_epoch()?;
            let ranked = match reader.cache.take(&key) {
                Some(cached) => cached,
                None => reader.rank(expression, excluded_json, limit, term)?,
            };
            let rows = rank_rows(&reader.db, &ranked)?;
            reader.cache.put(key, ranked);
            Ok(rows)
        })
    }

    /// Materialise an explicit ranked list: the `retrieve_expansion` interleave
    /// selects rows from several per-term rankings and reads their bodies once.
    fn materialize(&mut self, ranked: &[(i64, f64)]) -> Result<Vec<Hit>, QueryError> {
        self.in_snapshot(|reader| materialize(&reader.db, ranked))
    }

    /// `sag2.py:454-464`: pin one read snapshot for the statistics lookup, the
    /// ranking query and the `chunks` lookup.
    fn in_snapshot<T>(
        &mut self,
        run: impl FnOnce(&mut Self) -> Result<T, QueryError>,
    ) -> Result<T, QueryError> {
        let own_transaction = self.db.is_autocommit();
        if own_transaction {
            self.db.execute_batch("BEGIN")?;
        }
        let result = run(self);
        if own_transaction && !self.db.is_autocommit() {
            self.db.execute_batch("ROLLBACK")?;
        }
        result
    }

    fn cache_key(
        &self,
        expression: &str,
        excluded: &[i64],
        limit: usize,
        term: Option<&str>,
    ) -> CacheKey {
        (
            expression.to_owned(),
            excluded.to_vec(),
            limit,
            term.map(str::to_owned),
        )
    }

    /// `data_version` pins the read snapshot and detects writes by other
    /// connections (`sag2.py:470-476`).
    fn refresh_epoch(&mut self) -> Result<(), QueryError> {
        let epoch = (self.data_version()?, self.db.total_changes());
        if self.epoch != Some(epoch) {
            self.cache.clear();
            if self.epoch.is_some() {
                self.rank_stats.clear();
            }
            self.epoch = Some(epoch);
        }
        Ok(())
    }

    fn rank(
        &mut self,
        expression: &str,
        excluded_json: &str,
        limit: usize,
        term: Option<&str>,
    ) -> Result<Vec<(i64, f64)>, QueryError> {
        if !self.rank_stats.contains_key(expression) {
            let blob: Option<Option<Vec<u8>>> = self
                .db
                .query_row(SAG_STATS_SQL, [expression], |row| row.get(0))
                .optional()?;
            self.rank_stats
                .insert(expression.to_owned(), blob.flatten().unwrap_or_default());
        }
        // Borrowed, not cloned: the pruning branch is the only reader that needs
        // the blob and it now runs after the guard (`retrieve.rs` Q-6).
        let stats: &[u8] = self
            .rank_stats
            .get(expression)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let query = match term {
            Some(term) => format!("({expression}) AND {}", quote_term(term)),
            None => expression.to_owned(),
        };

        if term.is_none() && limit >= 100 {
            let phrases = quoted_phrases(expression);
            let idfs = decode_idfs(stats)?;
            if phrases.len() >= 8 && idfs.len() == phrases.len() {
                let selected = top_idf_indices(&idfs);
                let subset = selected
                    .iter()
                    .map(|&index| format!("\"{}\"", phrases[index]))
                    .collect::<Vec<_>>()
                    .join(" OR ");
                let possible = run_query(
                    &self.db,
                    &pruned_sql(),
                    stats,
                    &query,
                    excluded_json,
                    limit,
                    Some(&subset),
                )?;
                // `sum()` here is the compensated Python 3.12 sum (`sag2.py:514`).
                let bound = 2.2
                    * py312::sum(
                        idfs.iter()
                            .enumerate()
                            .filter(|(index, _)| !selected.contains(index))
                            .map(|(_, idf)| *idf),
                    );
                if possible.len() == limit
                    && possible.last().is_some_and(|(_, score)| -*score > bound)
                {
                    return Ok(possible);
                }
            }
        }
        Ok(run_query(
            &self.db,
            BASE_SQL,
            stats,
            &query,
            excluded_json,
            limit,
            None,
        )?)
    }

    /// `self.frequency(term)` (`sag2.py:582-591`): the body column's row count.
    fn frequency(&self, term: &str) -> Result<i64, QueryError> {
        let expression = format!("body : {}", quote_term(term));
        let mut statement = self.db.prepare_cached(FREQUENCY_SQL)?;
        statement
            .query_row([expression.as_str()], |row| row.get(0))
            .map_err(QueryError::from)
    }

    /// `self.has_match(expression, excluded)` (`sag2.py:444-452`).
    fn has_match(&self, expression: &str, excluded_json: &str) -> Result<bool, QueryError> {
        let mut statement = self.db.prepare_cached(HAS_MATCH_SQL)?;
        let found: Option<i64> = statement
            .query_row(rusqlite::params![expression, excluded_json], |row| {
                row.get(0)
            })
            .optional()
            .map_err(QueryError::from)?;
        Ok(found.is_some())
    }
}

/// `load_rank_extension` (`sag2.py:424-425`) for one connection.
///
/// Public so a caller holding its own read-only connection (Gate D's index
/// comparison) can run the reference `sag_bm25` SQL.
#[allow(unsafe_code)]
pub fn register_rank(db: &Connection) -> Result<(), OpenError> {
    // SAFETY: the handle is valid for as long as `db` is alive, and
    // `sag_register_rank` only prepares one statement on that connection.
    let handle = unsafe { db.handle() } as *mut sag2_rank_sys::sqlite3;
    // SAFETY: same live handle as above; not used after `db` is dropped.
    unsafe { sag2_rank_sys::register(handle) }
        .map_err(|error| OpenError::RankExtension(error.code()))
}

/// A pool of read-only readers, opened on first use.
pub(crate) struct QueryPool {
    path: PathBuf,
    options: QueryOptions,
    /// Cold until [`warm`](Self::warm); `Reader::open` is the only fallible
    /// step, so the pool stays constructible from an infallible builder entry
    /// point.
    readers: OnceLock<Vec<Mutex<Reader>>>,
    /// Serialises the one-time open so two racing first queries cannot build
    /// two pools; released on failure so a later call may retry.
    init: Mutex<()>,
    next: AtomicUsize,
}

impl QueryPool {
    /// No I/O, no error: the connections are opened by [`warm`](Self::warm) or
    /// the first query.
    pub(crate) fn new(path: &Path, options: QueryOptions) -> Self {
        QueryPool {
            path: path.to_owned(),
            options,
            readers: OnceLock::new(),
            init: Mutex::new(()),
            next: AtomicUsize::new(0),
        }
    }

    /// Open every reader now.
    ///
    /// Idempotent; the first caller does the work and its failure
    /// ([`OpenError::RankExtension`], [`OpenError::Sqlite`]) is the caller's.
    /// This is the only producer of `RankExtension`, so the read-only open
    /// entry points call it before returning and a builder entry point never
    /// does.
    pub(crate) fn warm(&self) -> Result<(), OpenError> {
        self.readers().map(|_| ())
    }

    /// The warm reader slice, opening the pool on first use.
    ///
    /// Check → lock → re-check → build → set: the `init` guard makes the
    /// one-time open single-flight.  A failed [`Reader::open`] returns the
    /// error unchanged and leaves the pool cold, so the next call retries.
    fn readers(&self) -> Result<&[Mutex<Reader>], OpenError> {
        if let Some(readers) = self.readers.get() {
            return Ok(readers);
        }
        let _guard = self
            .init
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(readers) = self.readers.get() {
            return Ok(readers);
        }
        let mut readers = Vec::with_capacity(self.workers());
        for _ in 0..self.workers() {
            readers.push(Mutex::new(Reader::open(
                &self.path,
                self.options.cache_entries,
            )?));
        }
        let _ = self.readers.set(readers);
        Ok(self.readers.get().expect("just set above"))
    }

    /// The configured number of read-only connections
    /// (`QueryOptions::workers`, clamped to at least one).
    ///
    /// This answers before any connection exists, so the async semaphore and
    /// callers that shape their own fan-out do not depend on the lazy open.
    pub(crate) fn workers(&self) -> usize {
        self.options.workers.max(1)
    }

    pub(crate) fn retrieve(
        &self,
        expression: &str,
        excluded: &[i64],
        excluded_json: &str,
        limit: usize,
        term: Option<&str>,
    ) -> Result<Vec<Hit>, QueryError> {
        let readers = self.readers().map_err(QueryError::Pool)?;
        let slot = self.next.fetch_add(1, Ordering::Relaxed) % readers.len();
        let mut reader = readers[slot]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader.retrieve(expression, excluded, excluded_json, limit, term)
    }

    /// [`retrieve`](Self::retrieve) without the row body (`retrieve.rs` Q-1),
    /// on a fixed reader slot.
    ///
    /// The parallel per-term dispatch pins worker `w` to slot `w`, so two
    /// workers never contend for one connection.  The call holds exactly one
    /// `Mutex<Reader>` for its whole duration.
    pub(crate) fn retrieve_rows_on(
        &self,
        slot: usize,
        expression: &str,
        excluded: &[i64],
        excluded_json: &str,
        limit: usize,
        term: Option<&str>,
    ) -> Result<Vec<RankedRow>, QueryError> {
        let readers = self.readers().map_err(QueryError::Pool)?;
        let slot = slot % readers.len();
        let mut reader = readers[slot]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader.retrieve_rows(expression, excluded, excluded_json, limit, term)
    }

    /// Materialise an explicit ranked list once the interleave has chosen it.
    pub(crate) fn materialize(&self, ranked: &[(i64, f64)]) -> Result<Vec<Hit>, QueryError> {
        let readers = self.readers().map_err(QueryError::Pool)?;
        let slot = self.next.fetch_add(1, Ordering::Relaxed) % readers.len();
        let mut reader = readers[slot]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader.materialize(ranked)
    }

    /// The reference runs this on `self.db`, the writer connection; any reader
    /// returns the same count.
    pub(crate) fn frequency(&self, term: &str) -> Result<i64, QueryError> {
        let readers = self.readers().map_err(QueryError::Pool)?;
        let slot = self.next.fetch_add(1, Ordering::Relaxed) % readers.len();
        let reader = readers[slot]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader.frequency(term)
    }

    /// [`frequency`](Self::frequency) on a fixed reader slot (`expansion_terms`
    /// dispatches its probes by stride, one slot per worker).
    pub(crate) fn frequency_on(&self, slot: usize, term: &str) -> Result<i64, QueryError> {
        let readers = self.readers().map_err(QueryError::Pool)?;
        let slot = slot % readers.len();
        let reader = readers[slot]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader.frequency(term)
    }

    pub(crate) fn has_match(
        &self,
        expression: &str,
        excluded_json: &str,
    ) -> Result<bool, QueryError> {
        let readers = self.readers().map_err(QueryError::Pool)?;
        let slot = self.next.fetch_add(1, Ordering::Relaxed) % readers.len();
        let reader = readers[slot]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader.has_match(expression, excluded_json)
    }

    /// Whether the readers have been opened (`#[cfg(test)]`).
    #[cfg(test)]
    pub(crate) fn is_warm(&self) -> bool {
        self.readers.get().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::{QueryOptions, QueryPool};
    use crate::open::OpenError;
    use crate::retrieve::QueryError;

    #[test]
    fn a_broken_pool_maps_to_a_query_error() {
        // A directory is not a database: `Reader::open` — the lazy step under
        // test — fails, and no test seam is needed to reach it.
        let pool = QueryPool::new(&std::env::temp_dir(), QueryOptions::default());
        match pool.warm() {
            Err(OpenError::Sqlite(_)) => {}
            other => panic!("a directory is not a database: {other:?}"),
        }
        assert!(!pool.is_warm(), "a failed warm leaves the pool cold");
        match pool.retrieve("\"term\"", &[], "[]", 10, None) {
            Err(QueryError::Pool(OpenError::Sqlite(_))) => {}
            other => panic!("unexpected result: {other:?}"),
        }
    }

    #[test]
    fn rank_extension_reaches_the_caller_unchanged() {
        assert_eq!(
            OpenError::RankExtension(1).to_string(),
            "sag_register_rank failed with SQLite code 1"
        );
        assert_eq!(
            QueryError::Pool(OpenError::RankExtension(1)).to_string(),
            "query pool: sag_register_rank failed with SQLite code 1"
        );
    }
}
