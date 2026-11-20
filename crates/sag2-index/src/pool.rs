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
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use sag2_core::quote_term;

use crate::open::OpenError;
use crate::py312;
use crate::retrieve::{
    decode_idfs, materialize, pruned_sql, quoted_phrases, rank_rows, run_query, top_idf_indices,
    Hit, QueryError, RankKey, RankRequest, RankedRow, BASE_SQL, SAG_STATS_SQL,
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
    /// `QUERY_CACHE_ENTRIES`: per-worker entries, summed into the pool's one
    /// shared ranking LRU and statistics map (`cache_entries × workers`).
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

/// A bounded LRU over `(i64, f64)` ranking lists with O(1) recency updates.
///
/// `entries` maps a key to its value and arena node; `slots` is the intrusive
/// doubly-linked recency list (MRU at `head`, LRU at `tail`); `free` recycles
/// evicted node indices.  A hit relinks four indices and clones the `Arc` — no
/// key walk and no allocation.  `slots.len() <= capacity` holds because an
/// insertion at capacity recycles the evicted tail's slot instead of growing
/// the arena.  Eviction order is unobservable (it is never part of a result).
struct QueryCache {
    capacity: usize,
    entries: HashMap<RankKey, Entry>,
    slots: Vec<Slot>,
    free: Vec<u32>,
    head: Option<u32>,
    tail: Option<u32>,
}

struct Entry {
    value: Arc<Vec<(i64, f64)>>,
    node: u32,
}

struct Slot {
    key: RankKey,
    prev: Option<u32>,
    next: Option<u32>,
}

impl QueryCache {
    fn new(capacity: usize) -> Self {
        QueryCache {
            capacity,
            entries: HashMap::new(),
            slots: Vec::new(),
            free: Vec::new(),
            head: None,
            tail: None,
        }
    }

    /// The cached list, relinked to the young end of the recency list.
    fn get(&mut self, key: &RankKey) -> Option<Arc<Vec<(i64, f64)>>> {
        let entry = self.entries.get(key)?;
        let value = Arc::clone(&entry.value);
        let node = entry.node;
        self.touch(node);
        Some(value)
    }

    fn put(&mut self, key: RankKey, value: Arc<Vec<(i64, f64)>>) {
        if self.capacity == 0 {
            return;
        }
        if let Some(node) = self.entries.get(&key).map(|entry| entry.node) {
            self.entries.get_mut(&key).expect("checked above").value = value;
            self.touch(node);
            return;
        }
        let node = self.allocate(key.clone());
        self.entries.insert(key, Entry { value, node });
        self.push_front(node);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.slots.clear();
        self.free.clear();
        self.head = None;
        self.tail = None;
    }

    /// A free arena index for `key`, evicting the LRU tail when the arena is
    /// full so the slot count never exceeds `capacity`.
    fn allocate(&mut self, key: RankKey) -> u32 {
        if let Some(node) = self.free.pop() {
            self.slots[node as usize] = Slot {
                key,
                prev: None,
                next: None,
            };
            return node;
        }
        if self.slots.len() < self.capacity {
            let node = self.slots.len() as u32;
            self.slots.push(Slot {
                key,
                prev: None,
                next: None,
            });
            return node;
        }
        self.evict_one();
        let node = self.free.pop().expect("evicting the tail frees its slot");
        self.slots[node as usize] = Slot {
            key,
            prev: None,
            next: None,
        };
        node
    }

    /// Drop the least recently used entry and recycle its slot.
    fn evict_one(&mut self) {
        let Some(tail) = self.tail else {
            return;
        };
        self.unlink(tail);
        let key = self.slots[tail as usize].key.clone();
        self.entries.remove(&key);
        self.free.push(tail);
    }

    /// Move `node` to the young end of the recency list.
    fn touch(&mut self, node: u32) {
        if self.head == Some(node) {
            return;
        }
        self.unlink(node);
        self.push_front(node);
    }

    fn unlink(&mut self, node: u32) {
        let (prev, next) = {
            let slot = &self.slots[node as usize];
            (slot.prev, slot.next)
        };
        match prev {
            Some(prev) => self.slots[prev as usize].next = next,
            None => self.head = next,
        }
        match next {
            Some(next) => self.slots[next as usize].prev = prev,
            None => self.tail = prev,
        }
    }

    fn push_front(&mut self, node: u32) {
        let old_head = self.head;
        {
            let slot = &mut self.slots[node as usize];
            slot.prev = None;
            slot.next = old_head;
        }
        if let Some(old_head) = old_head {
            self.slots[old_head as usize].prev = Some(node);
        }
        self.head = Some(node);
        if self.tail.is_none() {
            self.tail = Some(node);
        }
    }
}

/// The state one open index shares across its readers.
///
/// One cache and one statistics map per pool, not per connection: reader
/// identity is not part of the functional key (`(expression, excluded, limit,
/// term)`), so a value any reader computed is valid for every reader.  The
/// `generation` counter is the database-state half of the key — a reader bumps
/// it when it observes a write — and an insert computed before a bump is
/// dropped instead of published under the new generation.
struct SharedQuery {
    inner: Mutex<SharedInner>,
}

struct SharedInner {
    /// Cap for both the ranking LRU and the statistics map.
    capacity: usize,
    /// Bumped whenever a reader observes a new `(data_version, total_changes)`.
    generation: u64,
    /// `ranking` expression -> `SAG_STATS_SQL` blob, evicted in insertion order
    /// once it exceeds `capacity` (a miss recomputes; output never changes).
    stats: HashMap<Arc<str>, Arc<Vec<u8>>>,
    stats_order: VecDeque<Arc<str>>,
    cache: QueryCache,
}

impl SharedQuery {
    fn new(capacity: usize) -> Self {
        SharedQuery {
            inner: Mutex::new(SharedInner {
                capacity,
                generation: 0,
                stats: HashMap::new(),
                stats_order: VecDeque::new(),
                cache: QueryCache::new(capacity),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SharedInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// Forget every value computed from an older database state.
    fn invalidate(&self) {
        let mut inner = self.lock();
        inner.generation += 1;
        inner.stats.clear();
        inner.stats_order.clear();
        inner.cache.clear();
    }

    fn ranking(&self, key: &RankKey) -> Option<Arc<Vec<(i64, f64)>>> {
        self.lock().cache.get(key)
    }

    /// Store `value` unless a reader invalidated the pool since it was
    /// computed.  A dropped insert costs nothing: the caller has the value.
    fn insert_ranking(&self, key: RankKey, value: Arc<Vec<(i64, f64)>>, generation: u64) {
        let mut inner = self.lock();
        if inner.generation == generation {
            inner.cache.put(key, value);
        }
    }

    /// The `sag_stats` blob for `expression`, computed on `db` on a miss.
    ///
    /// The shared lock is not held while the SQL runs: a lock held across the
    /// query would serialise the parallel dispatch.
    fn stats(&self, expression: &str, db: &Connection) -> Result<Arc<Vec<u8>>, QueryError> {
        let cached = {
            let inner = self.lock();
            inner.stats.get(expression).map(Arc::clone)
        };
        if let Some(blob) = cached {
            return Ok(blob);
        }
        let blob: Option<Option<Vec<u8>>> = db
            .query_row(SAG_STATS_SQL, [expression], |row| row.get(0))
            .optional()?;
        let blob = Arc::new(blob.flatten().unwrap_or_default());
        let generation = self.generation();
        self.insert_stats(Arc::from(expression), Arc::clone(&blob), generation);
        Ok(blob)
    }

    fn insert_stats(&self, expression: Arc<str>, blob: Arc<Vec<u8>>, generation: u64) {
        let mut inner = self.lock();
        if inner.generation != generation || inner.capacity == 0 {
            return;
        }
        if inner.stats.insert(Arc::clone(&expression), blob).is_none() {
            inner.stats_order.push_back(expression);
        }
        while inner.stats.len() > inner.capacity {
            let Some(oldest) = inner.stats_order.pop_front() else {
                break;
            };
            inner.stats.remove(&oldest);
        }
    }

    /// The number of cached statistics blobs (`#[cfg(test)]`).
    #[cfg(test)]
    fn stats_len(&self) -> usize {
        self.lock().stats.len()
    }
}

struct Reader {
    db: Connection,
    /// `Some` from [`open`](Reader::open) on, so the first query is not an
    /// epoch transition.
    epoch: Option<(i64, u64)>,
}

impl Reader {
    fn open(path: &Path) -> Result<Self, OpenError> {
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        // `_initialize_queries` (`sag2.py:424-425`) for every connection.
        db.execute_batch("PRAGMA mmap_size=2147483648")?;
        register_rank(&db)?;
        // Record the epoch this connection starts at: the first query then
        // compares against the state it opened on, so it is not mistaken for a
        // write and does not discard entries another reader just filled.
        let data_version: i64 = db
            .prepare_cached(DATA_VERSION_SQL)?
            .query_row([], |row| row.get(0))?;
        let epoch = (data_version, db.total_changes());
        Ok(Reader {
            db,
            epoch: Some(epoch),
        })
    }

    fn data_version(&self) -> Result<i64, rusqlite::Error> {
        let mut statement = self.db.prepare_cached(DATA_VERSION_SQL)?;
        statement.query_row([], |row| row.get(0))
    }

    fn retrieve(
        &mut self,
        shared: &SharedQuery,
        request: &RankRequest,
        term: Option<&str>,
    ) -> Result<Vec<Hit>, QueryError> {
        let key = request.key(term);
        self.in_snapshot(move |reader| {
            reader.refresh_epoch(shared)?;
            let ranked = reader.ranked(shared, &key, request, term)?;
            materialize(&reader.db, &ranked)
        })
    }

    /// [`retrieve`](Self::retrieve) without the row body (`retrieve.rs` Q-1).
    fn retrieve_rows(
        &mut self,
        shared: &SharedQuery,
        request: &RankRequest,
        term: Option<&str>,
    ) -> Result<Vec<RankedRow>, QueryError> {
        let key = request.key(term);
        self.in_snapshot(move |reader| {
            reader.refresh_epoch(shared)?;
            let ranked = reader.ranked(shared, &key, request, term)?;
            rank_rows(&reader.db, &ranked)
        })
    }

    /// The cache-or-compute step both retrieval shapes share.
    ///
    /// The generation is read before the statistics lookup and carried to the
    /// insert, so a value computed against a database state another reader has
    /// since invalidated is dropped rather than published under the new one.
    fn ranked(
        &mut self,
        shared: &SharedQuery,
        key: &RankKey,
        request: &RankRequest,
        term: Option<&str>,
    ) -> Result<Arc<Vec<(i64, f64)>>, QueryError> {
        if let Some(cached) = shared.ranking(key) {
            return Ok(cached);
        }
        let generation = shared.generation();
        let stats = shared.stats(&request.expression, &self.db)?;
        let ranked = Arc::new(self.rank(request, term, &stats)?);
        shared.insert_ranking(key.clone(), Arc::clone(&ranked), generation);
        Ok(ranked)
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

    /// `data_version` pins the read snapshot and detects writes by other
    /// connections (`sag2.py:470-476`).
    ///
    /// A change from this connection's recorded epoch invalidates the shared
    /// state: every value in it was computed from a database state this reader
    /// has now seen replaced.  A cold pool's first observation is not an
    /// invalidation — [`open`](Self::open) recorded the epoch it started at.
    fn refresh_epoch(&mut self, shared: &SharedQuery) -> Result<(), QueryError> {
        let epoch = (self.data_version()?, self.db.total_changes());
        if self.epoch != Some(epoch) {
            self.epoch = Some(epoch);
            shared.invalidate();
        }
        Ok(())
    }

    fn rank(
        &mut self,
        request: &RankRequest,
        term: Option<&str>,
        stats: &[u8],
    ) -> Result<Vec<(i64, f64)>, QueryError> {
        let expression: &str = &request.expression;
        let excluded_json = request.excluded_json.as_str();
        let limit = request.limit;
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
    /// The one cache and statistics map every reader in this pool uses.
    shared: SharedQuery,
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
            shared: SharedQuery::new(options.cache_entries.saturating_mul(options.workers.max(1))),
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
            readers.push(Mutex::new(Reader::open(&self.path)?));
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

    /// Compute one hop's `ranking` statistics before the parallel dispatch.
    ///
    /// Without this, a cold hop lets up to `min(terms, workers)` workers miss
    /// the shared map together and run the same `SAG_STATS_SQL` each; priming
    /// makes the count one per `(expression, generation)`.  The reader slot is
    /// the round-robin one, the same a serial caller would take.
    pub(crate) fn prime_stats(&self, request: &RankRequest) -> Result<(), QueryError> {
        let readers = self.readers().map_err(QueryError::Pool)?;
        let slot = self.next.fetch_add(1, Ordering::Relaxed) % readers.len();
        let mut reader = readers[slot]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader.refresh_epoch(&self.shared)?;
        self.shared.stats(&request.expression, &reader.db)?;
        Ok(())
    }

    pub(crate) fn retrieve(
        &self,
        request: &RankRequest,
        term: Option<&str>,
    ) -> Result<Vec<Hit>, QueryError> {
        let readers = self.readers().map_err(QueryError::Pool)?;
        let slot = self.next.fetch_add(1, Ordering::Relaxed) % readers.len();
        let mut reader = readers[slot]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader.retrieve(&self.shared, request, term)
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
        request: &RankRequest,
        term: Option<&str>,
    ) -> Result<Vec<RankedRow>, QueryError> {
        let readers = self.readers().map_err(QueryError::Pool)?;
        let slot = slot % readers.len();
        let mut reader = readers[slot]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader.retrieve_rows(&self.shared, request, term)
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

    /// The number of cached statistics blobs (`#[cfg(test)]`).
    #[cfg(test)]
    fn stats_len(&self) -> usize {
        self.shared.stats_len()
    }
}

#[cfg(test)]
mod tests {
    use super::{QueryOptions, QueryPool, QUERY_WORKERS};
    use crate::open::OpenError;
    use crate::retrieve::{QueryError, RankRequest};
    use crate::{CorpusIndex, Document, IndexOptions, Profile, RebuildPolicy};

    /// Build a one-document index in `directory` and return it cold.
    fn cold_index(directory: &tempfile::TempDir) -> CorpusIndex {
        let path = directory.path().join("index.sqlite");
        let corpus = [Document {
            title: "Anchor",
            text: "the anchor document with words",
            path: None,
            idx: None,
        }];
        let (index, _) = CorpusIndex::open(
            &path,
            &corpus,
            "fixture",
            IndexOptions {
                profile: Profile::Sag2ZhV1,
                rebuild: RebuildPolicy::Always,
                ..IndexOptions::default()
            },
        )
        .expect("build the fixture index");
        index
    }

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
        let request = RankRequest::new("\"term\"", &std::collections::BTreeSet::new(), 10);
        match pool.retrieve(&request, None) {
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

    #[test]
    fn stats_are_computed_once_per_expression() {
        let directory = tempfile::tempdir().expect("temp dir");
        let index = cold_index(&directory);
        let pool = &index.pool;
        let request = RankRequest::new("\"anchor\"", &std::collections::BTreeSet::new(), 10);
        pool.prime_stats(&request).expect("prime the stats map");
        // One hop's per-term retrievals share one `ranking` expression: the
        // stats blob is a function of that expression alone, so all twenty
        // calls must find (or insert) exactly one entry.
        for position in 0..20 {
            let term = format!("anchor{position}");
            pool.retrieve_rows_on(position % QUERY_WORKERS, &request, Some(&term))
                .expect("a per-term retrieval");
        }
        assert_eq!(pool.stats_len(), 1, "one expression, one stats blob");
    }
}
