//! The ranking LRU one pool shares across its readers ([`QueryCache`]); the pool, its
//! readers and its statistics map are in `pool.rs`.

use std::collections::HashMap;
#[cfg(test)]
use std::collections::HashSet;
use std::sync::Arc;

use crate::pool::Ranked;
use crate::retrieve::RankKey;

/// A bounded LRU over [`Ranked`] ranking lists with O(1) recency updates.
///
/// `entries` maps a key to its value and arena node; `slots` is the intrusive
/// doubly-linked recency list (MRU at `head`, LRU at `tail`); `free` recycles
/// evicted node indices.  A hit relinks four indices and clones the `Arc` — no
/// key walk and no allocation.  `slots.len() <= capacity` holds because an
/// insertion at capacity recycles the evicted tail's slot instead of growing
/// the arena.  Eviction order is unobservable (it is never part of a result).
pub(crate) struct QueryCache {
    capacity: usize,
    pub(crate) entries: HashMap<RankKey, Entry>,
    pub(crate) slots: Vec<Slot>,
    pub(crate) free: Vec<u32>,
    pub(crate) head: Option<u32>,
    pub(crate) tail: Option<u32>,
}

pub(crate) struct Entry {
    value: Arc<Ranked>,
    node: u32,
}

pub(crate) struct Slot {
    key: RankKey,
    prev: Option<u32>,
    next: Option<u32>,
}

impl QueryCache {
    pub(crate) fn new(capacity: usize) -> Self {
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
    pub(crate) fn get(&mut self, key: &RankKey) -> Option<Arc<Ranked>> {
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

    pub(crate) fn put(&mut self, key: RankKey, value: Arc<Ranked>) {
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

    pub(crate) fn clear(&mut self) {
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
    pub(crate) fn audit(&self, site: &str) {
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
    pub(crate) fn peek(&self, key: &RankKey) -> Option<&Arc<Ranked>> {
        self.entries.get(key).map(|entry| &entry.value)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;
    use std::sync::Arc;

    use super::{QueryCache, Ranked};
    use crate::pool::tests::{key, pool};
    use crate::pool::{QueryOptions, QueryPool};
    use crate::retrieve::{Hit, RankRequest};
    use crate::{
        CorpusIndex, Document, DocumentIdx, IndexOptions, Profile, PruningDecision, RebuildPolicy,
    };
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
}
