//! Read-only connection pool with the reference epoch semantics
//! (`sag2.py:466-549`, `sag2.py:551-565`).
//!
//! Python keeps one reader connection per worker thread, each with its own
//! `OrderedDict` cache and its own `(PRAGMA data_version, total_changes)` epoch.
//! The Rust pool keeps the `workers` independent read-only connections and the
//! per-connection epoch, but shares the state: one ranking cache and one
//! statistics map per pool ([`SharedQuery`]), so a value any reader computed is
//! valid for every reader.  Dispatch is round-robin and, with the state shared,
//! which connection serves a call cannot change its hits — `workers = 1` and
//! `workers = 8` must return identical results (tested in `tests/gate_a.rs`).
//! A reader that observes a write invalidates the pool-wide state (design §D3)
//! and re-checks the signature, provenance and statistics the open validated:
//! a rebuild from another corpus is [`QueryError::IndexReplaced`], never rows
//! from one corpus scored with another's cached statistics.
//!
//! The connections are opened lazily.  [`QueryPool::new`] is infallible and does
//! no I/O, so a builder entry point — which never queries — does not pay for a
//! reader pool it never uses.  [`QueryPool::warm`] is the only place a reader
//! can fail to open, and the read-only open entry points call it before
//! returning; a query against a cold, broken pool reports the failure as
//! [`QueryError::Pool`] instead.

#[cfg(test)]
use std::collections::HashSet;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use sag2_core::quote_term;

use crate::open::{refuse_wal, IndexIdentity, OpenError};
use crate::py312;
use crate::retrieve::{
    decode_idfs, pruned_sql, quoted_phrases, rank_rows, run_query, top_idf_indices, Hit,
    Materializer, PruningDecision, QueryError, RankKey, RankRequest, RankedRow, Retrieval,
    BASE_SQL, SAG_STATS_SQL,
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryOptions {
    /// Number of read-only connections; clamped to at least one.
    pub workers: usize,
    /// `QUERY_CACHE_ENTRIES`: per-worker entries, summed into the pool's one
    /// shared ranking LRU and statistics map (`cache_entries × workers`).
    pub cache_entries: usize,
    /// The source tree a `source_dir` (contentless) index rebuilds chunk text
    /// from (`sag2.py:533-558`).
    ///
    /// A contentless index opened without it is
    /// [`OpenError::SourceDirRequired`](crate::OpenError::SourceDirRequired).
    /// A materialised index **ignores** it: the rows already carry `content`,
    /// so the value is cleared at open and cannot change a result.
    pub source_dir: Option<PathBuf>,
}

impl Default for QueryOptions {
    fn default() -> Self {
        QueryOptions {
            workers: QUERY_WORKERS,
            cache_entries: QUERY_CACHE_ENTRIES,
            source_dir: None,
        }
    }
}

/// A cached ranking list and how the hop-0 pruning branch produced it.
///
/// The decision is part of the cached value because it is a deterministic
/// property of the cache key: recomputing a hit would report the same branch.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Ranked {
    /// `(chunk id, score)` in result order.
    pub(crate) rows: Vec<(i64, f64)>,
    /// The branch's decision (`sag2.py:500-520`); never
    /// [`PruningDecision::NotAttempted`] for a per-term retrieval.
    pub(crate) pruning: PruningDecision,
}

/// A bounded LRU over [`Ranked`] ranking lists with O(1) recency updates.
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
    value: Arc<Ranked>,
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
    fn get(&mut self, key: &RankKey) -> Option<Arc<Ranked>> {
        #[cfg(test)]
        if self.capacity == 0 {
            // A zero-capacity cache never publishes, so the miss below cannot
            // hide an entry; audit that shape like any other exit.
            assert!(
                self.entries.is_empty() && self.slots.is_empty() && self.free.is_empty(),
                "cache.get: a zero-capacity cache holds an entry"
            );
            self.audit("cache.get(empty)");
        }
        let entry = self.entries.get(key)?;
        let value = Arc::clone(&entry.value);
        let node = entry.node;
        self.touch(node);
        #[cfg(test)]
        self.audit("cache.get");
        Some(value)
    }

    fn put(&mut self, key: RankKey, value: Arc<Ranked>) {
        if self.capacity == 0 {
            #[cfg(test)]
            {
                // The early return is the only path at capacity zero: nothing
                // was published, and the arena must still be empty.
                assert!(
                    self.entries.is_empty() && self.slots.is_empty() && self.free.is_empty(),
                    "cache.put: a zero-capacity cache holds an entry"
                );
                self.audit("cache.put(empty)");
            }
            return;
        }
        if let Some(node) = self.entries.get(&key).map(|entry| entry.node) {
            self.entries.get_mut(&key).expect("checked above").value = value;
            self.touch(node);
            #[cfg(test)]
            self.audit("cache.put");
            return;
        }
        let node = self.allocate(key.clone());
        self.entries.insert(key, Entry { value, node });
        self.push_front(node);
        #[cfg(test)]
        self.audit("cache.put");
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.slots.clear();
        self.free.clear();
        self.head = None;
        self.tail = None;
        #[cfg(test)]
        self.audit("cache.clear");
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

    /// Assert the slab-linked recency list is intact (`#[cfg(test)]`).
    ///
    /// The arena is a partition: every slot is either a live entry reachable
    /// from `head` through `next` or a recycled index in `free`, never both and
    /// never neither.  `entries.len() + free.len() == slots.len()` therefore
    /// rules out both a leaked slot and a double free, and walking the list
    /// with the cycle bound rules out a corrupt link pair.  The arena never
    /// exceeds `capacity`, because an insertion at capacity recycles the
    /// evicted tail's slot instead of growing it.
    #[cfg(test)]
    fn audit(&self, site: &str) {
        assert!(
            self.slots.len() <= self.capacity,
            "{site}: the arena holds {} slots for capacity {}",
            self.slots.len(),
            self.capacity
        );
        assert!(
            self.entries.len() <= self.capacity,
            "{site}: {} entries for capacity {}",
            self.entries.len(),
            self.capacity
        );
        assert!(
            self.free.len() <= self.slots.len(),
            "{site}: {} free slots in an arena of {}",
            self.free.len(),
            self.slots.len()
        );
        assert_eq!(
            self.entries.len() + self.free.len(),
            self.slots.len(),
            "{site}: live entries plus free slots do not partition the arena"
        );
        let mut free = HashSet::with_capacity(self.free.len());
        for &slot in &self.free {
            assert!(
                (slot as usize) < self.slots.len(),
                "{site}: free slot {slot} is outside the arena"
            );
            assert!(free.insert(slot), "{site}: slot {slot} was freed twice");
        }
        let mut live = 0usize;
        let mut previous = None;
        let mut cursor = self.head;
        while let Some(node) = cursor {
            assert!(
                (node as usize) < self.slots.len(),
                "{site}: a recency link points at {node}, outside the arena"
            );
            assert!(!free.contains(&node), "{site}: free slot {node} is linked");
            let slot = &self.slots[node as usize];
            assert_eq!(
                slot.prev, previous,
                "{site}: slot {node}'s prev link is broken"
            );
            match self.entries.get(&slot.key) {
                Some(entry) => assert_eq!(
                    entry.node, node,
                    "{site}: slot {node} is linked but the entry points elsewhere"
                ),
                None => panic!("{site}: slot {node} is linked but its key has no entry"),
            }
            live += 1;
            assert!(live <= self.slots.len(), "{site}: the recency list cycles");
            previous = Some(node);
            cursor = slot.next;
        }
        assert_eq!(previous, self.tail, "{site}: the tail link is broken");
        assert_eq!(
            live,
            self.entries.len(),
            "{site}: the recency list holds {live} of {} entries",
            self.entries.len()
        );
        assert_eq!(
            self.head.is_none(),
            self.tail.is_none(),
            "{site}: head and tail disagree on emptiness"
        );
    }
}

#[cfg(test)]
impl QueryCache {
    /// The ranking stored for `key`, read without the recency update
    /// [`get`](Self::get) performs on a hit (`#[cfg(test)]`).
    ///
    /// A test that inspects the cache between two calls must not make the
    /// entry it finds young again: the eviction it is about to observe would
    /// no longer fall on the least recently used entry.
    fn peek(&self, key: &RankKey) -> Option<&Arc<Ranked>> {
        self.entries.get(key).map(|entry| &entry.value)
    }
}

/// The two points a test can inject an interleaving at (`#[cfg(test)]`).
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Seam {
    /// Inside [`SharedQuery::stats`], after `SAG_STATS_SQL` produced the blob
    /// and before [`SharedQuery::insert_stats`] publishes it — the point where
    /// a writer's invalidation can land between the generation sample and the
    /// statistics insert.
    BeforeStatsInsert,
    /// Inside [`Reader::ranked`], after the statistics insert and before
    /// [`SharedQuery::insert_ranking`] publishes the ranking.
    BeforeRankingInsert,
}

/// A hook one [`Seam`] runs (`#[cfg(test)]`), so a test can drive the
/// interleaving that decides which generation labels the two inserts.
#[cfg(test)]
type RankedHook = Box<dyn FnOnce(&SharedQuery) + Send>;

/// The generation label of each [`Reader::ranked`] call in progress on this
/// thread (`#[cfg(test)]`).
///
/// `ranked` samples the generation once and carries it to both inserts, so the
/// insert guards are only sound while the label is still that one sample.  The
/// guard records it and the two publish sites compare the label they were given
/// with it, which makes "one sample, one label" an assertion rather than a
/// convention.  A thread that is not inside `ranked` has no label recorded, so
/// the direct `SharedQuery` tests can publish without one.
///
/// Samples are kept per pool in a stack: a nested `ranked` on another pool (or
/// the same one) pushes its own entry and pops exactly that entry, so the
/// enclosing call stays guarded, and a publish into one pool is compared only
/// with that pool's sample — never with a sample another pool's nested call
/// left on the thread.
#[cfg(test)]
mod label {
    use std::cell::RefCell;

    // The `(pool, generation)` samples of the `ranked` calls in progress on
    // this thread, innermost last.
    thread_local! {
        static SAMPLED: RefCell<Vec<(usize, u64)>> = const { RefCell::new(Vec::new()) };
    }

    /// The identity a sample is keyed by: the pool's address.
    fn pool_key(pool: &super::SharedQuery) -> usize {
        std::ptr::from_ref(pool) as usize
    }

    /// Records the label for one `ranked` call on `pool` and removes it on
    /// drop, so an early `?` return, a panic unwind or a nested call leaves
    /// every enclosing sample intact.
    pub(super) struct Sampled {
        pool: usize,
    }

    impl Sampled {
        pub(super) fn new(pool: &super::SharedQuery, generation: u64) -> Self {
            let pool = pool_key(pool);
            SAMPLED.with(|samples| samples.borrow_mut().push((pool, generation)));
            Sampled { pool }
        }
    }

    impl Drop for Sampled {
        fn drop(&mut self) {
            SAMPLED.with(|samples| {
                let mut samples = samples.borrow_mut();
                if let Some(index) = samples.iter().rposition(|(pool, _)| *pool == self.pool) {
                    samples.remove(index);
                }
            });
        }
    }

    /// Assert a publish into `pool` carries that pool's sampled label, when it
    /// has one.
    pub(super) fn audit(pool: &super::SharedQuery, site: &str, generation: u64) {
        let pool = pool_key(pool);
        SAMPLED.with(|samples| {
            let samples = samples.borrow();
            if let Some((_, sampled)) = samples.iter().rev().find(|(key, _)| *key == pool) {
                assert_eq!(
                    *sampled, generation,
                    "{site} published a value labeled {generation}, but its call on this pool \
                     sampled {sampled}"
                );
            }
        });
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
///
/// # Concurrency validation
///
/// A `#[cfg(test)]` auditor runs after every publish, every dropped publish
/// and every invalidation — in the zero-capacity configuration too, where the
/// publish sites first assert they retained nothing, so no supported capacity
/// goes unchecked.  It asserts that a published value's label equals both the
/// state's generation and the generation its call sampled, that `stats`,
/// `stats_order` and the ranking LRU never exceed `capacity`, that
/// `stats_order` is duplicate-free and holds exactly the `stats` keys, and
/// that the cache's live entries plus free slabs partition an arena no larger
/// than `capacity` (no leaked or doubly freed slot).  Two deterministic
/// interleavings — `Seam::BeforeStatsInsert` and `Seam::BeforeRankingInsert` —
/// drop an `invalidate` between the generation sample and each insert and
/// assert the superseded blob/ranking is dropped and the next call recomputes
/// a bit-identical value.  A four-reader / one-writer stress test compares
/// every round to a reference pool, asserts that at least one invalidation
/// landed inside a reader call, and asserts that at least one publish was
/// dropped because its generation had already been replaced.
///
/// This is protocol coverage, **not** race detection: ThreadSanitizer and loom
/// were unavailable (no nightly toolchain manifest, the machine is offline with
/// no `rust-src`, and the state is `std::sync`, which loom cannot model), so
/// the tests assert the invariants and the observable results rather than
/// memory-model legality.
struct SharedQuery {
    inner: Mutex<SharedInner>,
    /// The field of the first identity mismatch any reader observed.
    ///
    /// Latched, never cleared: once a handle has seen the file replaced, every
    /// later call on every reader of this pool refuses until the path is
    /// reopened.  Without it the refusal was one-shot per reader — the next
    /// call found an unchanged epoch and served the replaced file.
    replaced: OnceLock<String>,
    /// The seam armed by [`intercept_ranked`](SharedQuery::intercept_ranked)
    /// and the hook it runs, consumed by the first matching
    /// [`Reader::ranked`] call (`#[cfg(test)]`).
    #[cfg(test)]
    seam: Mutex<Option<(Seam, RankedHook)>>,
    /// How many computed values a publish site dropped because a reader had
    /// already replaced the generation they were labeled with (`#[cfg(test)]`).
    ///
    /// A test can count invalidations without observing a rejected value; this
    /// counter is the evidence that a value computed under the old state
    /// actually reached a publish site and was discarded, not merely that a
    /// new generation was observed between two calls.
    #[cfg(test)]
    dropped: AtomicU64,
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
            replaced: OnceLock::new(),
            #[cfg(test)]
            seam: Mutex::new(None),
            #[cfg(test)]
            dropped: AtomicU64::new(0),
        }
    }

    /// The latched replacement, if any reader has observed one.
    fn replaced(&self) -> Option<&str> {
        self.replaced.get().map(String::as_str)
    }

    /// Latch the first replacement this pool observed; later calls keep the
    /// original field.
    fn latch(&self, field: &str) {
        let _ = self.replaced.set(field.to_owned());
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, SharedInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// The number of publishes dropped because their generation was already
    /// superseded (`#[cfg(test)]`).
    #[cfg(test)]
    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Forget every value computed from an older database state.
    fn invalidate(&self) {
        let mut inner = self.lock();
        inner.generation += 1;
        inner.stats.clear();
        inner.stats_order.clear();
        inner.cache.clear();
        #[cfg(test)]
        {
            // (b) After a bump nothing labeled with an older generation is
            // left for a later lookup to read as current: both maps and the
            // arena are empty and the auditor finds no orphans.
            assert!(
                inner.stats.is_empty() && inner.stats_order.is_empty(),
                "invalidate left a statistics entry behind"
            );
            assert!(
                inner.cache.entries.is_empty()
                    && inner.cache.slots.is_empty()
                    && inner.cache.free.is_empty()
                    && inner.cache.head.is_none()
                    && inner.cache.tail.is_none(),
                "invalidate left a ranking entry behind"
            );
            inner.audit("invalidate");
        }
    }

    /// Arm `hook` for the next [`Reader::ranked`] call at `seam`, replacing
    /// any hook that has not run yet (`#[cfg(test)]`).
    #[cfg(test)]
    fn intercept_ranked(&self, seam: Seam, hook: impl FnOnce(&SharedQuery) + Send + 'static) {
        *self
            .seam
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((seam, Box::new(hook)));
    }

    /// Run the armed hook when it belongs to `seam`, then disarm it
    /// (`#[cfg(test)]`).
    #[cfg(test)]
    fn run_seam(&self, seam: Seam) {
        let hook = {
            let mut armed = self
                .seam
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match armed.as_ref() {
                Some((point, _)) if *point == seam => armed.take().map(|(_, hook)| hook),
                _ => None,
            }
        };
        if let Some(hook) = hook {
            hook(self);
        }
    }

    fn ranking(&self, key: &RankKey) -> Option<Arc<Ranked>> {
        self.lock().cache.get(key)
    }

    /// Store `value` unless a reader invalidated the pool since it was
    /// computed.  A dropped insert costs nothing: the caller has the value.
    fn insert_ranking(&self, key: RankKey, value: Arc<Ranked>, generation: u64) {
        let mut inner = self.lock();
        if inner.generation == generation {
            #[cfg(test)]
            {
                // (a) The label is the state the value was computed from and
                // the generation this call sampled — never a fresh read.
                assert_eq!(
                    inner.generation, generation,
                    "insert_ranking published a ranking under generation {generation}"
                );
                label::audit(self, "insert_ranking", generation);
            }
            inner.cache.put(key, value);
        } else {
            // A reader saw the write that replaced the state this ranking was
            // computed from: drop it rather than publish it as current.
            #[cfg(test)]
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        #[cfg(test)]
        {
            // A supported configuration can forbid caching altogether; both
            // publish paths then still assert they retained nothing.
            assert!(
                inner.capacity > 0
                    || (inner.cache.entries.is_empty()
                        && inner.cache.slots.is_empty()
                        && inner.cache.free.is_empty()),
                "insert_ranking: a zero-capacity state retained a ranking"
            );
            inner.audit("insert_ranking");
        }
    }

    /// The `sag_stats` blob for `expression`, computed on `db` on a miss.
    ///
    /// `generation` is the generation the caller read **before** this SQL ran,
    /// so the blob is published under the state it was computed from (design
    /// §D3's insert guard).  The shared lock is not held while the SQL runs: it
    /// guards only the maps, so a miss on one reader does not block another
    /// reader's query.
    fn stats(
        &self,
        expression: &str,
        db: &Connection,
        generation: u64,
    ) -> Result<Arc<Vec<u8>>, QueryError> {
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
        #[cfg(test)]
        self.run_seam(Seam::BeforeStatsInsert);
        self.insert_stats(Arc::from(expression), Arc::clone(&blob), generation);
        Ok(blob)
    }

    fn insert_stats(&self, expression: Arc<str>, blob: Arc<Vec<u8>>, generation: u64) {
        let mut inner = self.lock();
        if inner.generation != generation || inner.capacity == 0 {
            #[cfg(test)]
            {
                if inner.generation != generation {
                    // The blob was computed from a state another reader has
                    // already replaced: drop it rather than publish it as
                    // current.
                    self.dropped.fetch_add(1, Ordering::Relaxed);
                }
                if inner.capacity == 0 {
                    assert!(
                        inner.stats.is_empty() && inner.stats_order.is_empty(),
                        "insert_stats: a zero-capacity state retained a blob"
                    );
                }
                inner.audit("insert_stats(dropped)");
            }
            return;
        }
        #[cfg(test)]
        {
            // (a) The blob's label is the state it was computed from and the
            // generation this call sampled, not a fresh read after the SQL.
            assert_eq!(
                inner.generation, generation,
                "insert_stats published a blob under generation {generation}"
            );
            label::audit(self, "insert_stats", generation);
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
        #[cfg(test)]
        inner.audit("insert_stats");
    }

    /// The number of cached statistics blobs (`#[cfg(test)]`).
    #[cfg(test)]
    fn stats_len(&self) -> usize {
        self.lock().stats.len()
    }
}

#[cfg(test)]
impl SharedInner {
    /// Assert the shared state's protocol invariants (`#[cfg(test)]`).
    ///
    /// Called after every publish, every dropped publish and every
    /// invalidation, so a test that drives the state through the real code
    /// paths cannot set one invariant aside:
    ///
    /// * (c) both maps and the ranking arena stay within `capacity`, and
    ///   `stats_order` is a duplicate-free FIFO holding exactly the keys
    ///   `stats` holds;
    /// * (d) the cache's live entries plus its free slabs partition the arena,
    ///   which never exceeds `capacity` — a slot is never leaked, linked twice
    ///   or freed twice;
    /// * (b) is upheld by [`SharedQuery::invalidate`], which empties all three
    ///   and calls this, and (a) at the two publish sites, which compare the
    ///   published label with the state and with the call's sample.
    fn audit(&self, site: &str) {
        assert!(
            self.stats.len() <= self.capacity,
            "{site}: stats holds {} blobs for capacity {}",
            self.stats.len(),
            self.capacity
        );
        assert!(
            self.stats_order.len() <= self.capacity,
            "{site}: stats_order holds {} keys for capacity {}",
            self.stats_order.len(),
            self.capacity
        );
        assert_eq!(
            self.stats_order.len(),
            self.stats.len(),
            "{site}: stats_order and stats disagree on the entry count"
        );
        let mut seen = HashSet::with_capacity(self.stats_order.len());
        for expression in &self.stats_order {
            assert!(
                seen.insert(expression.as_ref()),
                "{site}: stats_order repeats {:?}",
                expression
            );
            assert!(
                self.stats.contains_key(expression),
                "{site}: stats_order holds {:?} with no blob",
                expression
            );
        }
        self.cache.audit(site);
    }
}

struct Reader {
    db: Connection,
    /// The `(PRAGMA data_version, total_changes)` this connection last
    /// observed, recorded by [`open`](Reader::open) so the first query is not
    /// an epoch transition.
    epoch: (i64, u64),
}

impl Reader {
    fn open(path: &Path) -> Result<Self, OpenError> {
        // The entry point that built this pool checked the file when it
        // opened; a builder entry point leaves the pool cold until the first
        // query, and a `-wal` or a WAL-mode file can be put in its place
        // meanwhile.  The same refusal as `open::inspect`, before SQLite
        // opens the pair (CVE-2026-119375).
        refuse_wal(
            path,
            |path, wal| OpenError::WalBeside { path, wal },
            |path| OpenError::WalMode { path },
        )?;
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
        Ok(Reader { db, epoch })
    }

    fn data_version(&self) -> Result<i64, rusqlite::Error> {
        let mut statement = self.db.prepare_cached(DATA_VERSION_SQL)?;
        statement.query_row([], |row| row.get(0))
    }

    /// The cache-or-compute step both retrieval shapes share.
    ///
    /// The generation is read before the statistics lookup and carried to the
    /// insert, so a value computed against a database state another reader has
    /// since invalidated is dropped rather than published under the new one.
    /// That one sample labels **both** inserts; `intercept_ranked` is the
    /// test-only seam that pins it, and the `#[cfg(test)]` label guard asserts
    /// each publish still carries this sample.
    fn ranked(
        &mut self,
        shared: &SharedQuery,
        key: &RankKey,
        request: &RankRequest,
        term: Option<&str>,
    ) -> Result<Arc<Ranked>, QueryError> {
        if let Some(cached) = shared.ranking(key) {
            return Ok(cached);
        }
        let generation = shared.generation();
        #[cfg(test)]
        let _sampled = label::Sampled::new(shared, generation);
        let stats = shared.stats(&request.expression, &self.db, generation)?;
        #[cfg(test)]
        shared.run_seam(Seam::BeforeRankingInsert);
        let ranked = Arc::new(self.rank(request, term, &stats)?);
        shared.insert_ranking(key.clone(), Arc::clone(&ranked), generation);
        Ok(ranked)
    }

    /// `data_version` pins the read snapshot and detects writes by other
    /// connections (`sag2.py:470-476`).
    ///
    /// A change from this connection's recorded epoch invalidates the shared
    /// state: every value in it was computed from a database state this reader
    /// has now seen replaced.  A cold pool's first observation is not an
    /// invalidation — [`open`](Self::open) recorded the epoch it started at.
    ///
    /// The commit may be the same corpus rebuilt in place or another corpus:
    /// the identity decides.  An unchanged identity (same signature,
    /// provenance and statistics) keeps the in-memory statistics valid and the
    /// new epoch is recorded.  Any difference means the rows this snapshot
    /// holds and the statistics this index cached describe different corpora,
    /// which is [`QueryError::IndexReplaced`] rather than a mixed answer.
    ///
    /// The refusal is **latched on the pool** and the epoch is left
    /// unadvanced, so:
    ///
    /// * every later call on every reader of this pool refuses without
    ///   re-reading the file — the guard cannot be outrun by a second call, a
    ///   round-robin slot or a reader opened after the replacement;
    /// * a failed identity read (a table dropped by another writer, an I/O
    ///   error) does not commit the epoch, so the next query re-checks instead
    ///   of serving a file whose identity was never compared.
    ///
    /// The check runs inside the caller's read snapshot, so the facts it
    /// compares and the rows it guards come from the same database state.
    fn refresh_epoch(
        &mut self,
        shared: &SharedQuery,
        identity: &IndexIdentity,
    ) -> Result<(), QueryError> {
        if let Some(field) = shared.replaced() {
            return Err(QueryError::IndexReplaced {
                field: field.to_owned(),
            });
        }
        let epoch = (self.data_version()?, self.db.total_changes());
        if self.epoch == epoch {
            return Ok(());
        }
        shared.invalidate();
        match self.verdict(identity)? {
            Some(field) => {
                shared.latch(&field);
                Err(QueryError::IndexReplaced { field })
            }
            None => {
                // Commit only a verdict: an identity that could not be read
                // leaves the previous epoch in place, so the guard retries.
                self.epoch = epoch;
                Ok(())
            }
        }
    }

    /// [`IndexIdentity::changed_field`] with one retry.
    ///
    /// The retry covers a transient read failure (a page locked mid-write, an
    /// I/O hiccup) that would otherwise surface as a raw SQL error on a path
    /// that has already decided the file changed.  A second failure is typed as
    /// [`QueryError::IndexUnreadable`], and the unadvanced epoch means the next
    /// query retries rather than trusting the file.
    fn verdict(&self, identity: &IndexIdentity) -> Result<Option<String>, QueryError> {
        match identity.changed_field(&self.db) {
            Ok(verdict) => Ok(verdict),
            Err(_) => {
                identity
                    .changed_field(&self.db)
                    .map_err(|error| QueryError::IndexUnreadable {
                        source: error.into(),
                    })
            }
        }
    }

    fn rank(
        &mut self,
        request: &RankRequest,
        term: Option<&str>,
        stats: &[u8],
    ) -> Result<Ranked, QueryError> {
        let expression: &str = &request.expression;
        let excluded_json = request.excluded_json.as_str();
        let limit = request.limit;
        let query = match term {
            Some(term) => format!("({expression}) AND {}", quote_term(term)),
            None => expression.to_owned(),
        };

        let mut pruning = PruningDecision::NotAttempted;
        if term.is_none() && limit >= 100 {
            let phrases = quoted_phrases(expression);
            let idfs = decode_idfs(stats)?;
            if phrases.len() >= 8 && idfs.len() == phrases.len() {
                pruning = PruningDecision::Rejected;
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
                    return Ok(Ranked {
                        rows: possible,
                        pruning: PruningDecision::Accepted,
                    });
                }
            }
        }
        Ok(Ranked {
            rows: run_query(
                &self.db,
                BASE_SQL,
                stats,
                &query,
                excluded_json,
                limit,
                None,
            )?,
            pruning,
        })
    }
}

/// One pinned read snapshot for a query, shared by every statement it issues.
///
/// `retrieve` and `retrieve_rows` are one statement, but the expansion path is
/// a burst: `expansion_terms` probes `frequency` for every unknown term and
/// `retrieve_expansion` probes `has_match` and `repair_names` per term before
/// its per-term retrievals.  Paying the epoch sample and a `BEGIN`/`ROLLBACK`
/// snapshot per probe put a measurable cost on every expansion query (measured
/// 2026-11-21: +3.4 % p50 on an expansion-heavy fixture), so the pool opens
/// **one** session per public entry point: the snapshot is pinned once, the
/// identity is verified once, and every helper reuses the same transaction.
/// The guard is not weakened: the statements a session issues and the identity
/// it verified belong to the same snapshot.
pub(crate) struct Session<'a> {
    reader: std::sync::MutexGuard<'a, Reader>,
    shared: &'a SharedQuery,
    /// Whether this session opened the transaction, and therefore rolls it
    /// back on drop.  A session is never nested — it owns the reader's mutex —
    /// so this is `true` unless a caller already held a transaction.
    own_transaction: bool,
    /// The chunk-body materialiser for this query: a materialised index reads
    /// the row, a contentless one reads each document's source file once.
    materializer: Materializer<'a>,
}

impl Session<'_> {
    /// `CorpusIndex.retrieve` (`sag2.py:454-464`) without a new snapshot.
    pub(crate) fn retrieve(
        &mut self,
        request: &RankRequest,
        term: Option<&str>,
    ) -> Result<Vec<Hit>, QueryError> {
        let key = request.key(term);
        let ranked = self.reader.ranked(self.shared, &key, request, term)?;
        self.materializer.materialize(&self.reader.db, &ranked.rows)
    }

    /// [`retrieve`](Self::retrieve) plus the hop-0 pruning decision.
    ///
    /// Only an unrestricted retrieval reaches the branch (`sag2.py:500-520`),
    /// so this helper takes no `term`: a caller that needs a per-term list uses
    /// [`retrieve_rows`](Self::retrieve_rows).
    pub(crate) fn retrieve_with_decision(
        &mut self,
        request: &RankRequest,
    ) -> Result<Retrieval, QueryError> {
        let key = request.key(None);
        let ranked = self.reader.ranked(self.shared, &key, request, None)?;
        Ok(Retrieval {
            hits: self
                .materializer
                .materialize(&self.reader.db, &ranked.rows)?,
            pruning: ranked.pruning,
        })
    }

    /// [`retrieve`](Self::retrieve) without the row body (`retrieve.rs` Q-1).
    pub(crate) fn retrieve_rows(
        &mut self,
        request: &RankRequest,
        term: Option<&str>,
    ) -> Result<Vec<RankedRow>, QueryError> {
        let key = request.key(term);
        let ranked = self.reader.ranked(self.shared, &key, request, term)?;
        rank_rows(&self.reader.db, &ranked.rows)
    }

    /// Materialise an explicit ranked list: the `retrieve_expansion` interleave
    /// selects rows from several per-term rankings and reads their bodies once.
    pub(crate) fn materialize(&mut self, ranked: &[(i64, f64)]) -> Result<Vec<Hit>, QueryError> {
        self.materializer.materialize(&self.reader.db, ranked)
    }

    /// `self.frequency(term)` (`sag2.py:582-591`): the body column's row count.
    pub(crate) fn frequency(&mut self, term: &str) -> Result<i64, QueryError> {
        let expression = format!("body : {}", quote_term(term));
        let mut statement = self.reader.db.prepare_cached(FREQUENCY_SQL)?;
        statement
            .query_row([expression.as_str()], |row| row.get(0))
            .map_err(QueryError::from)
    }

    /// `self.has_match(expression, excluded)` (`sag2.py:444-452`).
    pub(crate) fn has_match(
        &mut self,
        expression: &str,
        excluded_json: &str,
    ) -> Result<bool, QueryError> {
        let mut statement = self.reader.db.prepare_cached(HAS_MATCH_SQL)?;
        let found: Option<i64> = statement
            .query_row(rusqlite::params![expression, excluded_json], |row| {
                row.get(0)
            })
            .optional()
            .map_err(QueryError::from)?;
        Ok(found.is_some())
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        // A read-only `ROLLBACK` cannot fail in a way that changes a result:
        // the connection closing releases the snapshot anyway.  The explicit
        // rollback is what keeps a long-lived reader out of a stale snapshot
        // between queries.
        if self.own_transaction && !self.reader.db.is_autocommit() {
            let _ = self.reader.db.execute_batch("ROLLBACK");
        }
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
    /// What the open validated about the file, compared again whenever a
    /// reader observes a commit or opens late (see [`IndexIdentity`]).
    identity: IndexIdentity,
    next: AtomicUsize,
}

impl QueryPool {
    /// No I/O, no error: the connections are opened by [`warm`](Self::warm) or
    /// the first query.
    pub(crate) fn new(path: &Path, options: QueryOptions, identity: IndexIdentity) -> Self {
        let entries = options.cache_entries.saturating_mul(options.workers.max(1));
        QueryPool {
            path: path.to_owned(),
            options,
            readers: OnceLock::new(),
            init: Mutex::new(()),
            shared: SharedQuery::new(entries),
            identity,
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
        // A builder entry point leaves the pool cold, so the file may have been
        // rebuilt between the open that validated the statistics and this
        // warm: verify the identity once for the reader set, before the epochs
        // recorded by `Reader::open` make the replacement look like the state
        // the pool started on.  One check for the pool, not one per connection,
        // keeps the statistics row parsed once per warm.
        {
            let reader = readers[0]
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(field) = self.identity.changed_field(&reader.db)? {
                return Err(OpenError::IndexReplaced { field });
            }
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

    /// The next reader in round-robin order, locked.
    ///
    /// One selection site for every query entry point: the state is shared, so
    /// the slot is inconsequential for hits, and a pool error is mapped once.
    fn next_reader(&self) -> Result<std::sync::MutexGuard<'_, Reader>, QueryError> {
        let readers = self.readers().map_err(QueryError::Pool)?;
        let slot = self.next.fetch_add(1, Ordering::Relaxed) % readers.len();
        Ok(readers[slot]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()))
    }

    /// Pin one read snapshot for a query: the reader is selected, the
    /// transaction opened and the file's identity verified once.
    ///
    /// Every public read entry point starts here, so the epoch sample and the
    /// identity comparison happen once per query even when the query issues a
    /// burst of helper statements (`expansion_terms`' frequency probes,
    /// `retrieve_expansion`' per-term `has_match`/`retrieve_rows`).  A latched
    /// replacement, or an identity that no longer matches, fails here — before
    /// the caller issues the first statement.
    pub(crate) fn session(&self) -> Result<Session<'_>, QueryError> {
        let reader = self.next_reader()?;
        let own_transaction = reader.db.is_autocommit();
        if own_transaction {
            reader.db.execute_batch("BEGIN")?;
        }
        let mut session = Session {
            reader,
            shared: &self.shared,
            own_transaction,
            materializer: Materializer::new(self.options.source_dir.as_deref()),
        };
        let shared = session.shared;
        session.reader.refresh_epoch(shared, &self.identity)?;
        Ok(session)
    }

    pub(crate) fn retrieve(
        &self,
        request: &RankRequest,
        term: Option<&str>,
    ) -> Result<Vec<Hit>, QueryError> {
        self.session()?.retrieve(request, term)
    }

    /// [`Session::retrieve_with_decision`] on a fresh session.
    pub(crate) fn retrieve_with_decision(
        &self,
        request: &RankRequest,
    ) -> Result<Retrieval, QueryError> {
        self.session()?.retrieve_with_decision(request)
    }

    /// [`Session::retrieve_rows`] on a fresh session (`#[cfg(test)]`).
    ///
    /// The expansion path holds one session across its burst; these tests drive
    /// single calls and compare them to a reference pool.
    #[cfg(test)]
    fn retrieve_rows(
        &self,
        request: &RankRequest,
        term: Option<&str>,
    ) -> Result<Vec<RankedRow>, QueryError> {
        self.session()?.retrieve_rows(request, term)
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
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{mpsc, Arc};
    use std::time::{Duration, Instant};

    use rusqlite::Connection;

    use super::{label, QueryCache, QueryOptions, QueryPool, Ranked, Seam, SharedQuery};
    use crate::open::OpenError;
    use crate::retrieve::{Hit, QueryError, RankKey, RankRequest, RankedRow};
    use crate::{
        CorpusIndex, Document, DocumentIdx, IndexOptions, Profile, PruningDecision, RebuildPolicy,
    };

    /// The identity `open_readonly_with` would have built for `path`.
    ///
    /// These tests construct a pool directly, so they supply the facts the
    /// open entry point normally hands over.
    fn identity(path: &Path) -> crate::open::IndexIdentity {
        crate::open::IndexIdentity::read(path).expect("read the fixture identity")
    }

    /// A pool over `path` with the given options and the fixture's identity.
    fn pool(path: &Path, options: QueryOptions) -> QueryPool {
        QueryPool::new(path, options, identity(path))
    }

    /// Build a one-document index in `directory`, returning its path and the
    /// built (cold) index.
    fn cold_index(directory: &tempfile::TempDir) -> (PathBuf, CorpusIndex) {
        let path = directory.path().join("index.sqlite");
        let corpus = [Document {
            title: "Anchor",
            text: "the anchor document with words",
            path: None,
            idx: DocumentIdx::Absent,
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
        (path, index)
    }

    /// A cache key for one expression, built the way `ranked` builds it.
    fn key(expression: &str) -> RankKey {
        RankRequest::new(expression, &BTreeSet::new(), 10).key(None)
    }

    #[test]
    fn a_broken_pool_maps_to_a_query_error() {
        // A directory is not a database: `Reader::open` — the lazy step under
        // test — fails, and no test seam is needed to reach it.
        let pool = QueryPool::new(
            &std::env::temp_dir(),
            QueryOptions::default(),
            // Never consulted: the connection cannot open, so the identity is
            // not reached.
            crate::open::IndexIdentity::new(
                String::new(),
                None,
                std::sync::Arc::new(crate::Statistics::default()),
            ),
        );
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
        let (_, index) = cold_index(&directory);
        let pool = &index.pool;
        let request = RankRequest::new("\"anchor\"", &std::collections::BTreeSet::new(), 10);
        // One hop's per-term retrievals share one `ranking` expression: the
        // first call computes the stats blob inside the session's snapshot and
        // every later one finds it, so all twenty calls leave exactly one entry.
        let mut session = pool.session().expect("a session");
        for position in 0..20 {
            let term = format!("anchor{position}");
            session
                .retrieve_rows(&request, Some(&term))
                .expect("a per-term retrieval");
        }
        assert_eq!(pool.stats_len(), 1, "one expression, one stats blob");
    }

    #[test]
    fn stats_computed_under_a_superseded_generation_are_not_published() {
        // The W1 interleaving, driven without threads: A reads the generation
        // and runs `SAG_STATS_SQL`; B observes a write and invalidates; A
        // stores.  The blob is labeled with the generation A read, so the
        // store is dropped.  Sampling the generation after the SQL — the old
        // code — makes the guard compare it with itself and publishes the
        // stale blob under the new generation.
        let directory = tempfile::tempdir().expect("temp dir");
        let (_, index) = cold_index(&directory);
        let pool = &index.pool;
        let readers = pool.readers().expect("warm the pool");
        let mut reader = readers[0]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader
            .refresh_epoch(&pool.shared, &pool.identity)
            .expect("first epoch");
        let expression = "\"anchor\"";

        let stale = pool.shared.generation();
        pool.shared.invalidate();
        pool.shared
            .stats(expression, &reader.db, stale)
            .expect("the stats SQL runs");
        assert_eq!(
            pool.shared.stats_len(),
            0,
            "a blob labeled with the pre-SQL generation is dropped"
        );

        // Control: the same call labeled with the current generation stores.
        let current = pool.shared.generation();
        pool.shared
            .stats(expression, &reader.db, current)
            .expect("the stats SQL runs");
        assert_eq!(pool.shared.stats_len(), 1);
    }

    #[test]
    fn a_ranking_computed_from_superseded_stats_is_not_published() {
        // W1's ranking-side half, driven without threads: `ranked` samples the
        // generation once and labels both inserts with it.  The hook
        // invalidates between the statistics lookup and the ranking insert, so
        // both labels are superseded.  Re-sampling at `insert_ranking`
        // publishes a ranking derived from a blob computed under the older
        // state — the stats-side test above still passes, so only this test
        // fails.
        let directory = tempfile::tempdir().expect("temp dir");
        let (_, index) = cold_index(&directory);
        let pool = &index.pool;
        let readers = pool.readers().expect("warm the pool");
        let mut reader = readers[0]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader
            .refresh_epoch(&pool.shared, &pool.identity)
            .expect("first epoch");
        let request = RankRequest::new("\"anchor\"", &BTreeSet::new(), 10);
        let key = request.key(None);

        pool.shared
            .intercept_ranked(Seam::BeforeRankingInsert, |shared| shared.invalidate());
        let ranked = reader
            .ranked(&pool.shared, &key, &request, None)
            .expect("the ranking query runs");
        assert!(!ranked.rows.is_empty(), "the fixture expression matches");
        assert_eq!(
            pool.shared.generation(),
            1,
            "the hook invalidated once, between the two inserts"
        );
        assert_eq!(
            pool.shared.stats_len(),
            0,
            "the stats blob with the pre-invalidation label is dropped"
        );
        assert!(
            pool.shared.ranking(&key).is_none(),
            "the ranking computed from it is dropped, not published under the new generation"
        );

        // Control: the same call with no hook publishes both inserts.
        let ranked = reader
            .ranked(&pool.shared, &key, &request, None)
            .expect("the ranking query runs");
        assert!(!ranked.rows.is_empty());
        assert_eq!(pool.shared.stats_len(), 1);
        assert!(pool.shared.ranking(&key).is_some());
    }

    #[test]
    fn an_observed_write_invalidates_and_forces_recomputation() {
        let directory = tempfile::tempdir().expect("temp dir");
        let (path, index) = cold_index(&directory);
        let pool = &index.pool;
        let readers = pool.readers().expect("warm the pool");
        let mut reader = readers[0]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let expression = "\"anchor\"";

        reader
            .refresh_epoch(&pool.shared, &pool.identity)
            .expect("first epoch");
        let generation = pool.shared.generation();
        let first = pool
            .shared
            .stats(expression, &reader.db, generation)
            .expect("first stats");
        assert_eq!(
            pool.shared.generation(),
            0,
            "the epoch recorded at open is not a transition"
        );
        assert_eq!(pool.shared.stats_len(), 1);

        // A committed write through another connection moves `data_version`.
        let writer = Connection::open(&path).expect("open the index read-write");
        writer
            .execute_batch("CREATE TABLE probe(x)")
            .expect("commit a write");
        drop(writer);

        reader
            .refresh_epoch(&pool.shared, &pool.identity)
            .expect("observe the write");
        assert_eq!(
            pool.shared.generation(),
            1,
            "one invalidation per observed write"
        );
        assert_eq!(pool.shared.stats_len(), 0, "invalidation clears the map");
        let generation = pool.shared.generation();
        let second = pool
            .shared
            .stats(expression, &reader.db, generation)
            .expect("recompute the stats");
        assert!(
            !Arc::ptr_eq(&first, &second),
            "the cleared blob is recomputed, not served from the map"
        );
        assert_eq!(pool.shared.stats_len(), 1);

        reader
            .refresh_epoch(&pool.shared, &pool.identity)
            .expect("second epoch");
        assert_eq!(
            pool.shared.generation(),
            1,
            "no further write, no further invalidation"
        );
    }

    #[test]
    fn cache_at_capacity_touches_evicts_and_recycles() {
        let mut cache = QueryCache::new(2);
        let value = |score: f64| {
            Arc::new(Ranked {
                rows: vec![(1, score)],
                pruning: PruningDecision::NotAttempted,
            })
        };
        let first = key("\"a\"");
        let second = key("\"b\"");
        let third = key("\"c\"");

        cache.put(first.clone(), value(1.0));
        cache.put(second.clone(), value(2.0));
        assert_eq!(cache.slots.len(), 2);

        // Hit-touch: `first` becomes MRU, so `second` is the eviction victim.
        assert!(cache.get(&first).is_some());
        cache.put(third.clone(), value(3.0));
        assert_eq!(cache.slots.len(), 2, "the arena never exceeds capacity");
        assert!(cache.free.is_empty(), "the evicted slot is reused at once");
        assert!(
            cache.get(&second).is_none(),
            "the untouched key was evicted"
        );
        assert!(cache.get(&first).is_some());
        assert!(cache.get(&third).is_some());
        assert_eq!(cache.entries.len(), 2);

        // `clear` (reached through `invalidate`) resets the arena.
        cache.clear();
        assert!(cache.entries.is_empty() && cache.slots.is_empty() && cache.free.is_empty());
        assert_eq!((cache.head, cache.tail), (None, None));
        cache.put(first, value(1.0));
        assert_eq!(cache.slots.len(), 1, "the arena restarts after clear");

        // Capacity 0 stores nothing.
        let mut store_nothing = QueryCache::new(0);
        store_nothing.put(second, value(2.0));
        assert!(store_nothing.entries.is_empty() && store_nothing.slots.is_empty());
    }

    /// A built index over four documents — two about an anchor, two about a
    /// bridge, one chunk each — returning its path.  `"anchor" OR "bridge"`
    /// ranks four rows, and only the two bridge rows contain `bridge`.
    fn anchor_bridge_index(directory: &tempfile::TempDir) -> PathBuf {
        let path = directory.path().join("anchor-bridge.sqlite");
        let documents = [
            ("Anchor north", "the anchor rests on the north bank"),
            ("Anchor south", "the anchor rests on the south bank"),
            ("Bridge east", "the bridge crosses the river to the east"),
            ("Bridge west", "the bridge crosses the river to the west"),
        ];
        let corpus: Vec<Document> = documents
            .into_iter()
            .map(|(title, text)| Document {
                title,
                text,
                path: None,
                idx: DocumentIdx::Absent,
            })
            .collect();
        CorpusIndex::open(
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
        path
    }

    /// [`QueryPool::retrieve`], plus whether the ranking came from the cache.
    ///
    /// The reference counts a hit where it looks the key up (`if key in
    /// self._query_cache`, `sag2.py:492`); the port keeps no counter, so this
    /// reads what is stored for the key around the call.  A hit leaves that
    /// ranking in place; a miss stores a newly computed one.
    fn retrieve_reporting_a_hit(
        pool: &QueryPool,
        request: &RankRequest,
        term: Option<&str>,
    ) -> (Vec<Hit>, bool) {
        let key = request.key(term);
        let before = pool.shared.lock().cache.peek(&key).cloned();
        let hits = pool.retrieve(request, term).expect("the retrieval runs");
        let after = pool.shared.lock().cache.peek(&key).cloned();
        let from_cache = match (before, after) {
            (Some(before), Some(after)) => Arc::ptr_eq(&before, &after),
            _ => false,
        };
        (hits, from_cache)
    }

    /// `"bridge" in (row["title"] + row["content"]).lower()`: the reference's
    /// check that a hit matches the required term.
    fn mentions(hit: &Hit, term: &str) -> bool {
        let text = format!("{}{}", hit.title, hit.content).to_lowercase();
        text.contains(term)
    }

    /// `test_query_cache_preserves_filters_limit_and_only_stores_ids_and_scores`
    /// (`SAG-Benchmark/sag2/tests/test_sag2.py:176-197`).
    #[test]
    fn cache_key_preserves_excluded_limit_and_required_term() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = anchor_bridge_index(&directory);
        let pool = pool(&path, QueryOptions::default());
        let expression = "\"anchor\" OR \"bridge\"";
        let none = BTreeSet::new();
        // `_query_cache_hits` / `_query_cache_misses`, per call: whether the
        // cache served the ranking.
        let mut from_cache = Vec::new();
        let mut retrieve = |excluded: &BTreeSet<i64>, limit: usize, term: Option<&str>| {
            let request = RankRequest::new(expression, excluded, limit);
            let (hits, cached) = retrieve_reporting_a_hit(&pool, &request, term);
            from_cache.push(cached);
            hits
        };

        let mut original = retrieve(&none, 100, None);
        assert_eq!(retrieve(&none, 100, None), original);

        // Only `(id, score)` rows are cached — the reference's `isinstance`
        // check — so the hits are the caller's to change.
        original[0].title = "mutated caller result".to_owned();
        let after_mutation = retrieve(&none, 100, None);

        let excluded = BTreeSet::from([original[0].id]);
        let without = retrieve(&excluded, 100, None);
        let one = retrieve(&none, 1, None);
        let required = retrieve(&none, 100, Some("bridge"));

        // Three keys besides the original: the excluded set, the limit and the
        // required term are each part of the key.  So no later call shares the
        // first call's key, and each ranking is stored under its own.
        let first_key = RankRequest::new(expression, &none, 100).key(None);
        let excluded_request = RankRequest::new(expression, &excluded, 100);
        let limit_request = RankRequest::new(expression, &none, 1);
        let term_request = RankRequest::new(expression, &none, 100);
        let later_keys = [
            ("the excluded set", excluded_request.key(None)),
            ("the limit", limit_request.key(None)),
            ("the required term", term_request.key(Some("bridge"))),
        ];
        for (part, key) in &later_keys {
            assert!(
                *key != first_key,
                "{part} is part of the key: this call's key differs from the first call's"
            );
        }
        let keys = [
            first_key,
            excluded_request.key(None),
            limit_request.key(None),
            term_request.key(Some("bridge")),
        ];
        let stored = {
            let inner = pool.shared.lock();
            keys.iter().all(|key| inner.cache.peek(key).is_some())
        };
        assert!(stored, "each ranking is stored under its own key");

        // Two hits — the repeated call and the one after the mutation — and
        // four misses: `_query_cache_misses == 4`.
        assert_eq!(
            from_cache,
            [false, true, true, false, false, false],
            "only a repeated call is served from the cache"
        );

        assert_ne!(after_mutation[0].title, "mutated caller result");
        assert!(!without.is_empty(), "the other rows remain");
        assert!(
            without.iter().all(|hit| !excluded.contains(&hit.id)),
            "the excluded id is absent"
        );
        assert_eq!(one.len(), 1);
        assert!(
            required.len() < original.len(),
            "the required term keeps only the rows that match it"
        );
        assert!(required.iter().all(|hit| mentions(hit, "bridge")));
    }

    /// `test_query_cache_evicts_least_recently_used_entry`
    /// (`SAG-Benchmark/sag2/tests/test_sag2.py:225-235`).
    #[test]
    fn least_recently_used_entry_is_evicted() {
        let directory = tempfile::tempdir().expect("temp dir");
        let path = anchor_bridge_index(&directory);
        // `monkeypatch.setattr(sag2, "QUERY_CACHE_ENTRIES", 2)`.
        let pool = pool(
            &path,
            QueryOptions {
                workers: 1,
                cache_entries: 2,
                source_dir: None,
            },
        );
        let expression = "\"anchor\"";
        let none = BTreeSet::new();
        let mut from_cache = Vec::new();
        let mut retrieve = |limit: usize| {
            let request = RankRequest::new(expression, &none, limit);
            let (_, cached) = retrieve_reporting_a_hit(&pool, &request, None);
            from_cache.push(cached);
        };

        for limit in [1, 2, 1, 3] {
            retrieve(limit);
        }
        // Limits 1 and 3 are the entries left — the next call for each is a
        // hit — and 2 is gone: inserting 3 evicted it, because the third call
        // had made 1 the more recently used of the two.
        retrieve(1);
        retrieve(3);
        retrieve(2);
        // One hit inside the loop, two more for 1 and 3, and four misses.
        assert_eq!(
            from_cache,
            [false, false, true, false, true, true, false],
            "limit 2 was evicted; `_query_cache_misses == 4`"
        );
    }

    /// A second pool over `path`, opened fresh: its values were never subject
    /// to an invalidation, so a recomputation can be compared with it.
    fn fresh_pool(path: &Path) -> QueryPool {
        let pool = pool(
            path,
            QueryOptions {
                workers: 1,
                cache_entries: 4,
                source_dir: None,
            },
        );
        pool.warm().expect("warm the reference pool");
        pool
    }

    /// The ranked list a fresh reader computes for `request`.
    fn fresh_ranking(
        pool: &QueryPool,
        request: &RankRequest,
        term: Option<&str>,
    ) -> Vec<(i64, f64)> {
        let readers = pool.readers().expect("warm the reference pool");
        let mut reader = readers[0]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        reader
            .refresh_epoch(&pool.shared, &pool.identity)
            .expect("the reference reader's first epoch");
        let key = request.key(term);
        reader
            .ranked(&pool.shared, &key, request, term)
            .expect("the reference ranking runs")
            .as_ref()
            .rows
            .clone()
    }

    /// Compare two ranked lists down to the score bits.
    fn compare_ranking(
        actual: &[(i64, f64)],
        expected: &[(i64, f64)],
        context: &str,
    ) -> Result<(), String> {
        if actual.len() != expected.len() {
            return Err(format!(
                "{context}: {} rows, expected {}",
                actual.len(),
                expected.len()
            ));
        }
        for (position, (got, want)) in actual.iter().zip(expected).enumerate() {
            if got.0 != want.0 {
                return Err(format!(
                    "{context}: row {position} is id {}, expected {}",
                    got.0, want.0
                ));
            }
            if got.1.to_bits() != want.1.to_bits() {
                return Err(format!(
                    "{context}: row {position} score bits {:#018x}, expected {:#018x}",
                    got.1.to_bits(),
                    want.1.to_bits()
                ));
            }
        }
        Ok(())
    }

    /// Compare two ranked row lists down to the score bits.
    fn compare_rows(
        actual: &[RankedRow],
        expected: &[RankedRow],
        context: &str,
    ) -> Result<(), String> {
        if actual.len() != expected.len() {
            return Err(format!(
                "{context}: {} rows, expected {}",
                actual.len(),
                expected.len()
            ));
        }
        for (position, (got, want)) in actual.iter().zip(expected).enumerate() {
            if got.id != want.id || got.document_id != want.document_id {
                return Err(format!(
                    "{context}: row {position} is ({}, {}), expected ({}, {})",
                    got.id, got.document_id, want.id, want.document_id
                ));
            }
            if got.score.to_bits() != want.score.to_bits() {
                return Err(format!(
                    "{context}: row {position} score bits {:#018x}, expected {:#018x}",
                    got.score.to_bits(),
                    want.score.to_bits()
                ));
            }
        }
        Ok(())
    }

    #[test]
    fn the_statistics_fifo_evicts_the_oldest_key_and_stays_bounded() {
        let directory = tempfile::tempdir().expect("temp dir");
        let (_, index) = cold_index(&directory);
        let readers = index.pool.readers().expect("warm the pool");
        let reader = readers[0]
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A standalone two-entry state, so the bound is reached without
        // building a pool of that size.  `insert_stats` audits after every
        // publish, and the assertions below pin the FIFO's shape on the final
        // state.
        let shared = SharedQuery::new(2);
        for expression in ["\"anchor\"", "\"document\"", "\"words\""] {
            let generation = shared.generation();
            shared
                .stats(expression, &reader.db, generation)
                .expect("the stats SQL runs");
        }
        assert_eq!(shared.stats_len(), 2, "the map never exceeds its capacity");
        let inner = shared.lock();
        assert!(
            !inner.stats.contains_key("\"anchor\""),
            "the oldest expression is the one evicted"
        );
        assert!(
            inner
                .stats_order
                .iter()
                .all(|expression| inner.stats.contains_key(expression)),
            "stats_order holds exactly the keys stats holds, without repeats"
        );
        inner.audit("fifo");
    }

    #[test]
    fn both_ranked_seams_drop_values_labeled_with_a_superseded_generation() {
        // The interleaving matrix.  `ranked` samples the generation once and
        // labels both inserts with it; the hook's `invalidate` stands in for a
        // writer whose commit the reader observed.  `published_before` is the
        // statistics map's size the hook observes, which tells the two rows
        // apart: before `insert_stats` the blob is not published yet, before
        // `insert_ranking` it is (and `invalidate` then clears it).
        for (seam, published_before) in [
            (Seam::BeforeStatsInsert, 0usize),
            (Seam::BeforeRankingInsert, 1usize),
        ] {
            let directory = tempfile::tempdir().expect("temp dir");
            let (path, index) = cold_index(&directory);
            let pool = &index.pool;
            let request = RankRequest::new("\"anchor\"", &BTreeSet::new(), 10);
            let key = request.key(None);
            let reference = fresh_ranking(&fresh_pool(&path), &request, None);
            assert!(!reference.is_empty(), "{seam:?}: the fixture must match");

            let observed = Arc::new(AtomicUsize::new(usize::MAX));
            let seen = Arc::clone(&observed);
            pool.shared.intercept_ranked(seam, move |shared| {
                seen.store(shared.stats_len(), Ordering::SeqCst);
                shared.invalidate();
            });

            let ranked = {
                let readers = pool.readers().expect("warm the pool");
                let mut reader = readers[0]
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                reader
                    .refresh_epoch(&pool.shared, &pool.identity)
                    .expect("the reader's first epoch");
                reader
                    .ranked(&pool.shared, &key, &request, None)
                    .expect("the ranking query runs")
            };

            // The answer is still correct; only the publish is dropped.
            compare_ranking(
                &ranked.rows,
                &reference,
                &format!("{seam:?}: computation through the stale label"),
            )
            .unwrap_or_else(|difference| panic!("{difference}"));
            assert_eq!(
                observed.load(Ordering::SeqCst),
                published_before,
                "{seam:?}: the hook runs at its own insert point"
            );
            assert_eq!(
                pool.shared.generation(),
                1,
                "{seam:?}: the hook invalidated once"
            );
            assert_eq!(
                pool.shared.stats_len(),
                0,
                "{seam:?}: a blob labeled with the superseded generation is not current"
            );
            assert!(
                pool.shared.ranking(&key).is_none(),
                "{seam:?}: the ranking computed from it is not published either"
            );

            // The next call misses both maps, recomputes, and publishes a value
            // bit-identical to a fresh pool's.
            let rows = pool
                .retrieve_rows(&request, None)
                .expect("the next retrieval recomputes");
            let reference_rows = fresh_pool(&path)
                .retrieve_rows(&request, None)
                .expect("the fresh pool's retrieval");
            compare_rows(
                &rows,
                &reference_rows,
                &format!("{seam:?}: recomputed rows"),
            )
            .unwrap_or_else(|difference| panic!("{difference}"));
            compare_ranking(
                &fresh_ranking(pool, &request, None),
                &fresh_ranking(&fresh_pool(&path), &request, None),
                &format!("{seam:?}: recomputed ranking"),
            )
            .unwrap_or_else(|difference| panic!("{difference}"));
            assert_eq!(
                pool.shared.stats_len(),
                1,
                "{seam:?}: the recomputation publishes its blob"
            );
            assert!(
                pool.shared.ranking(&key).is_some(),
                "{seam:?}: the recomputation publishes its ranking"
            );
        }
    }

    #[test]
    fn a_zero_capacity_pool_answers_correctly_and_publishes_nothing() {
        // `cache_entries = 0` is a supported configuration (capacity zero) and
        // takes the insert paths' early return.  The audited early returns
        // assert nothing was published there; this drives a whole pool through
        // that configuration and checks the answers are still right.
        let directory = tempfile::tempdir().expect("temp dir");
        let (path, _index) = cold_index(&directory);
        let pool = pool(
            &path,
            QueryOptions {
                workers: 2,
                cache_entries: 0,
                source_dir: None,
            },
        );
        let request = RankRequest::new("\"anchor\"", &BTreeSet::new(), 10);
        let key = request.key(None);
        let expected = fresh_pool(&path)
            .retrieve_rows(&request, None)
            .expect("the reference retrieval runs");
        assert!(!expected.is_empty(), "the fixture expression matches");

        for round in 0..3 {
            let rows = pool
                .retrieve_rows(&request, None)
                .expect("a zero-capacity pool still answers");
            compare_rows(&rows, &expected, &format!("zero-capacity round {round}"))
                .unwrap_or_else(|difference| panic!("{difference}"));
            assert_eq!(pool.stats_len(), 0, "round {round}: no blob is retained");
            assert!(
                pool.shared.ranking(&key).is_none(),
                "round {round}: no ranking is retained"
            );
        }
        assert_eq!(pool.shared.generation(), 0, "no invalidation was observed");
        pool.shared.lock().audit("zero-capacity");
    }

    #[test]
    #[should_panic(expected = "published a value labeled 3")]
    fn a_nested_sample_does_not_disable_the_outer_label_guard() {
        // The sample stack must restore the outer entry when the inner guard
        // drops.  A plain overwrite leaves no sample behind, so the mismatched
        // publish below would go unchecked and this test would not panic.
        let outer = SharedQuery::new(4);
        let inner = SharedQuery::new(4);
        let _outer = label::Sampled::new(&outer, 1);
        {
            let _inner = label::Sampled::new(&inner, 2);
            label::audit(&inner, "nested sample", 2);
        }
        label::audit(&outer, "outer sample", 3);
    }

    #[test]
    fn a_sample_from_another_pool_does_not_trip_the_guard() {
        // A hook that publishes into the outer pool while a nested call on a
        // second pool is in progress must be judged against the outer pool's
        // own sample, not against the nested one.
        let outer = SharedQuery::new(4);
        let inner = SharedQuery::new(4);
        let _outer = label::Sampled::new(&outer, 1);
        {
            let _inner = label::Sampled::new(&inner, 2);
            label::audit(&outer, "outer publish during nesting", 1);
        }
        label::audit(&outer, "outer publish", 1);
    }

    #[test]
    fn concurrent_ranked_calls_match_a_reference_pool_under_invalidation() {
        const READERS: usize = 4;
        /// Stress floor: every reader always completes this many rounds, so the
        /// run keeps comparing against the reference pool under load.
        const MIN_ROUNDS: usize = 150;
        /// Hard cap: the floor is extended until a mid-call invalidation and a
        /// rejected publish have both been observed, but never past this many
        /// rounds.  Reaching it without both makes the assertions below fail
        /// instead of passing vacuously.
        const MAX_ROUNDS: usize = 600;
        /// The hard bound: a reader that does not report inside it is stuck on
        /// a lock, which is a protocol failure rather than a slow machine.
        const BUDGET: Duration = Duration::from_secs(5);

        /// Stops and joins the invalidating writer on every exit path, so a
        /// failed collection cannot leave it hot-spinning for the rest of the
        /// test binary.
        struct WriterGuard {
            stop: Arc<AtomicBool>,
            handle: Option<std::thread::JoinHandle<u64>>,
        }

        impl WriterGuard {
            fn shutdown(mut self) -> u64 {
                self.stop.store(true, Ordering::Relaxed);
                self.handle
                    .take()
                    .expect("the writer is joined once")
                    .join()
                    .expect("the invalidating writer")
            }
        }

        impl Drop for WriterGuard {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::Relaxed);
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
            }
        }

        let directory = tempfile::tempdir().expect("temp dir");
        let (path, _index) = cold_index(&directory);

        // The reference: one fresh pool, queried with no invalidation at all.
        let reference = fresh_pool(&path);
        let mut expected = Vec::new();
        for expression in ["\"anchor\"", "\"document\"", "\"words\"", "\"the\""] {
            let request = RankRequest::new(expression, &BTreeSet::new(), 10);
            let rows = reference
                .retrieve_rows(&request, None)
                .expect("the reference retrieval runs");
            expected.push((request, rows));
        }
        assert!(
            expected.iter().any(|(_, rows)| !rows.is_empty()),
            "at least one fixture query must match, or the comparison proves nothing"
        );
        let expected = Arc::new(expected);

        let pool = Arc::new(pool(
            &path,
            QueryOptions {
                workers: READERS,
                cache_entries: 2,
                source_dir: None,
            },
        ));
        pool.warm().expect("warm the pool");

        let stop = Arc::new(AtomicBool::new(false));
        let overlapped_total = Arc::new(AtomicUsize::new(0));
        let (sender, receiver) = mpsc::channel();
        let writer = WriterGuard {
            stop: Arc::clone(&stop),
            handle: Some({
                let pool = Arc::clone(&pool);
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let mut invalidations = 0u64;
                    while !stop.load(Ordering::Relaxed) {
                        pool.shared.invalidate();
                        invalidations += 1;
                        std::thread::yield_now();
                    }
                    invalidations
                })
            }),
        };
        let readers = (0..READERS)
            .map(|_| {
                let pool = Arc::clone(&pool);
                let expected = Arc::clone(&expected);
                let overlapped_total = Arc::clone(&overlapped_total);
                let sender = sender.clone();
                std::thread::spawn(move || {
                    let mut checked = 0usize;
                    let mut overlapped = 0usize;
                    let mut mismatches = Vec::new();
                    for round in 0..MAX_ROUNDS {
                        for (request, want) in expected.iter() {
                            // Sample the generation around the call, not around
                            // the loop: a change here means an invalidation
                            // landed inside this reader's own work.
                            let before = pool.shared.generation();
                            let result = pool
                                .session()
                                .and_then(|mut session| session.retrieve_rows(request, None));
                            if pool.shared.generation() != before {
                                overlapped += 1;
                                overlapped_total.fetch_add(1, Ordering::Relaxed);
                            }
                            match result {
                                Ok(rows) => {
                                    if let Err(difference) =
                                        compare_rows(&rows, want, &request.expression)
                                    {
                                        mismatches.push(difference);
                                    }
                                }
                                Err(error) => {
                                    mismatches.push(format!("{}: {error}", request.expression));
                                }
                            }
                            checked += 1;
                        }
                        // A fast machine can finish a round without catching an
                        // invalidation mid-call.  Keep the pool under load until
                        // an overlap and a rejected publish have both been
                        // observed, so green cannot mean single-threaded
                        // caching only; `MAX_ROUNDS` bounds the extension.
                        if round + 1 >= MIN_ROUNDS
                            && overlapped_total.load(Ordering::Relaxed) > 0
                            && pool.shared.dropped() > 0
                        {
                            break;
                        }
                    }
                    let _ = sender.send((checked, overlapped, mismatches));
                })
            })
            .collect::<Vec<_>>();
        drop(sender);

        // A deadlock shows up as a missing result rather than a hung suite:
        // the deadline is the hard bound this test promises.  A panicking
        // reader drops its sender, which surfaces as `Disconnected` at once.
        let deadline = Instant::now() + BUDGET;
        let mut checked = 0usize;
        let mut overlapped = 0usize;
        let mut mismatches = Vec::new();
        for _ in 0..READERS {
            let left = deadline.saturating_duration_since(Instant::now());
            match receiver.recv_timeout(left) {
                Ok((count, overlaps, problems)) => {
                    checked += count;
                    overlapped += overlaps;
                    mismatches.extend(problems);
                }
                Err(error) => panic!("a reader did not finish within {BUDGET:?}: {error}"),
            }
        }
        let invalidations = writer.shutdown();
        for reader in readers {
            reader.join().expect("a reader thread");
        }

        let dropped = pool.shared.dropped();
        assert!(
            checked >= READERS * MIN_ROUNDS * expected.len(),
            "every reader must complete at least {MIN_ROUNDS} rounds: {checked} readings"
        );
        assert_eq!(
            checked % expected.len(),
            0,
            "a reader stopped in the middle of a round"
        );
        assert!(
            invalidations > 0,
            "the writer must invalidate at least once"
        );
        // The non-degeneracy assertions: an invalidation must land inside a
        // reader's call, and a value computed under the replaced state must
        // actually reach a publish site and be dropped.  Without both, a green
        // run proves only that caching and the reference pool agree when no
        // reader is computing across a generation change.
        assert!(
            overlapped > 0,
            "no invalidation landed inside a reader call in {MAX_ROUNDS} rounds \
             ({checked} readings, {invalidations} invalidations)"
        );
        assert!(
            dropped > 0,
            "no publish was dropped under a superseded generation in {MAX_ROUNDS} \
             rounds ({checked} readings, {invalidations} invalidations)"
        );
        assert!(
            mismatches.is_empty(),
            "{} of {} readings differ from the reference pool; first: {}",
            mismatches.len(),
            checked,
            mismatches.first().map(String::as_str).unwrap_or("none")
        );
        println!(
            "stress: {checked} readings, {overlapped} overlapped invalidations, \
             {dropped} dropped publishes, {invalidations} invalidations"
        );
        // The auditor also ran inside every publish and invalidation; this
        // final pass documents the state the readers left behind.
        pool.shared.lock().audit("stress");
    }

    /// The pruning branch is observable only through
    /// `retrieve_with_decision`; both of its reachable outcomes are pinned
    /// here against a corpus whose shape decides them.
    #[test]
    fn pruning_decision_reports_the_branch_it_took() {
        const QUERY: &str = "内存 安全 借用 编译 运行 并发 线程 事务";
        // Every row holds all eight query terms once, so every IDF is the
        // 1e-6 floor and the restricted ranking returns all 120 rows.
        let accepted_directory = tempfile::tempdir().expect("temp dir");
        let titles: Vec<String> = (0..120).map(|position| format!("c{position}")).collect();
        let accepted_corpus: Vec<Document> = titles
            .iter()
            .map(|title| Document {
                title,
                text: QUERY,
                path: None,
                idx: DocumentIdx::Absent,
            })
            .collect();
        let accepted_path = accepted_directory.path().join("prune.sqlite");
        let (accepted, _) = CorpusIndex::open(
            &accepted_path,
            &accepted_corpus,
            "prune-accepted",
            IndexOptions {
                profile: Profile::Sag2ZhV1,
                rebuild: RebuildPolicy::Always,
                ..IndexOptions::default()
            },
        )
        .expect("build the accepting fixture");
        let expression = accepted.match_query(QUERY).expect("match_query");
        let retrieval = accepted
            .retrieve_with_decision(&expression, &BTreeSet::new(), 100)
            .expect("the pruning retrieval runs");
        assert_eq!(retrieval.hits.len(), 100);
        assert_eq!(
            retrieval.pruning,
            PruningDecision::Accepted,
            "every row matches every phrase, so the restricted ranking is accepted"
        );
        assert_eq!(
            accepted
                .retrieve_with_decision(&expression, &BTreeSet::new(), 10)
                .expect("a below-threshold retrieval")
                .pruning,
            PruningDecision::NotAttempted,
            "the branch needs limit >= 100"
        );

        // Five rare terms join the eight common ones in the top-IDF subset, but
        // every row still matches the eight common phrases: the restricted
        // ranking reaches the limit and its weakest score falls below the
        // acceptance bound.
        let rejected_directory = tempfile::tempdir().expect("temp dir");
        let rare = ["甲", "乙", "丙", "丁", "戊"];
        let rejected_titles: Vec<String> =
            (0..120).map(|position| format!("r{position}")).collect();
        let rejected_texts: Vec<String> = (0..120)
            .map(|position| {
                let base = QUERY.to_owned();
                match position {
                    0..=4 => format!("{base} {}", rare[position]),
                    _ => base,
                }
            })
            .collect();
        let rejected_corpus: Vec<Document> = rejected_titles
            .iter()
            .zip(&rejected_texts)
            .map(|(title, text)| Document {
                title,
                text,
                path: None,
                idx: DocumentIdx::Absent,
            })
            .collect();
        let rejected_path = rejected_directory.path().join("prune.sqlite");
        let (rejected, _) = CorpusIndex::open(
            &rejected_path,
            &rejected_corpus,
            "prune-rejected",
            IndexOptions {
                profile: Profile::Sag2ZhV1,
                rebuild: RebuildPolicy::Always,
                ..IndexOptions::default()
            },
        )
        .expect("build the rejecting fixture");
        let rejected_query = format!("{QUERY} {}", rare.join(" "));
        let rejected_expression = rejected.match_query(&rejected_query).expect("match_query");
        let retrieval = rejected
            .retrieve_with_decision(&rejected_expression, &BTreeSet::new(), 100)
            .expect("the pruning retrieval runs");
        assert_eq!(retrieval.hits.len(), 100);
        assert_eq!(
            retrieval.pruning,
            PruningDecision::Rejected,
            "the restricted ranking's weakest score is below the acceptance bound"
        );
    }
}
